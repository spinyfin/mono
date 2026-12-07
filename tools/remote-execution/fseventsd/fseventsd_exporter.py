#!/usr/bin/env python3
"""fseventsd's memory and the sources of file events on a Mac, for Prometheus.

fseventsd has grown to more than the RAM of a 16 GB CI Mac. This exporter
records what is needed to find out why, without root:

  * fseventsd's physical footprint and compressed memory (from `top`, which
    is setuid root and so can read another user's process; libproc's
    proc_pid_rusage answers EPERM for a root-owned process), its resident
    size and CPU time (from `ps`), its pid and start time (so restarts are
    visible), its thread and Mach port counts and its Mach message counters.
  * The host's current FSEvents event id, which fseventsd advances for every
    event it records: its rate is the host-wide event volume, whatever this
    exporter's own stream sees.
  * Event volume by path prefix, from an FSEventStream on "/". Each event is
    counted once, under the longest exported prefix of its directory. The set
    of prefixes is bounded and learned (see PrefixCounter).
  * What fseventsd itself says in the unified log, which an admin user can
    follow with `log stream`: one line for every stream a process without a
    bundle id registers (so: which command-line tools open event streams, and
    how often), and its errors. One of them, "event table has grown too
    large", was logged within minutes of the start of every runaway seen.
  * Its own cost: CPU seconds, peak resident size, and what its stream dropped.

Which processes hold streams right now, and whether one has stopped reading
its stream, cannot be read without root. A separate root-only collector
(fseventsd_clients.py) writes that to a file this exporter serves when it is
present and fresh. Similarly, the separate root-only watchdog
(fseventsd_watchdog.py) writes its restart counter, last-restart timestamp and
rate-limit state to a root-owned file this exporter serves when present and
fresh. State older than watchdog_max_age is still exported so last-check age
is visible, but the active rate-limited gauge is forced to 0.

The exporter never touches the directories it counts: paths are only ever
strings from the event stream. It only reads; it never signals fseventsd.

Started by the launchd agent com.brianduff.fseventsd-monitor, which
install-fseventsd-monitor.py writes. Listens on loopback and on the address in
its config (the host's Tailscale address), for Prometheus on the hub.
"""

import argparse
import atexit
import collections
import ctypes
import http.server
import json
import os
import re
import resource
import signal
import subprocess
import sys
import threading
import time

OTHER = b"other"
# The data volume is firmlinked into "/"; events can name either spelling.
DATA_VOLUME = b"/System/Volumes/Data"
# Opaque per-user and per-boot temporary trees: one bucket each, never split.
LEAVES = (b"/private/var/folders", b"/private/tmp")
# Under these, a prefix may be `depth` components below the user or volume.
DEEP_ROOTS = (b"Users", b"Volumes")

DEFAULTS = {
    "port": 9112,
    "listen_address": "",
    # Seconds between samples of the fseventsd process, and the length of the
    # window over which prefixes are judged.
    "sample_interval": 60,
    # Components below /Users/<user> or /Volumes/<volume> a prefix may reach.
    "depth": 4,
    # Every label value the events counter may ever have, "other" included.
    "max_prefixes": 40,
    # A prefix is exported once it carries this share of a window's events...
    "share": 0.02,
    # ...and at least this many, in this many windows in a row.
    "min_events": 200,
    "promote_after": 2,
    # False samples the fseventsd process only and subscribes to nothing: the
    # subscription is what costs fseventsd CPU (see ../README.md).
    "stream": True,
    # Seconds fseventsd may hold events before delivering a batch.
    "latency": 1.0,
    # The stream is stopped for `throttle_seconds` if handling its events took
    # more than this share of one core over a sample interval.
    "max_cpu_fraction": 0.25,
    "throttle_seconds": 600,
    # False does not follow fseventsd's messages in the unified log.
    "log_stream": True,
    "clients_file": "/private/var/run/fseventsd-clients.json",
    "clients_max_age": 1800,
    "watchdog_file": "/private/var/db/fseventsd-watchdog/state.json",
    "watchdog_plist": "/Library/LaunchDaemons/com.brianduff.fseventsd-watchdog.plist",
    "watchdog_script": "/usr/local/libexec/fseventsd-monitor/fseventsd_watchdog.py",
    # Well over 2x the 180 s LaunchDaemon interval, so a slow restart cannot
    # look stale, but a disabled or crashed watchdog drops the active gauge.
    "watchdog_max_age": 900,
}

TOP_STATS = "pid,mem,cmprs,threads,ports,faults,pageins,msgsent,msgrecv"
_UNITS = {"B": 1, "K": 1 << 10, "M": 1 << 20, "G": 1 << 30, "T": 1 << 40, "P": 1 << 50}

# FSEventStreamEventFlags (FSEvents.h).
KINDS = (
    ("created", 0x100),
    ("removed", 0x200),
    ("renamed", 0x800),
    ("modified", 0x1000),
    # Inode metadata, Finder info, owner and extended attribute changes.
    ("metadata", 0x400 | 0x2000 | 0x4000 | 0x8000),
    ("cloned", 0x400000),
)
# Events lost before they reached this stream; counts above then undercount.
DROPS = (
    ("must_scan_subdirs", 0x1),
    ("user_dropped", 0x2),
    ("kernel_dropped", 0x4),
)


# What fseventsd (and the FSEvents client library) says in the unified log,
# by a phrase of the message. Everything else it says counts as "other".
LOG_PREDICATE = 'subsystem == "com.apple.fsevents"'
LOG_EVENTS = (
    # "(filled 196608 / mask 0x3ffff)": fseventsd's in-memory event table is
    # three quarters full. Logged once, within minutes of the start of a runaway.
    ("event_table_too_large", "event table has grown too large"),
    ("mount_path_unresolved", "Could not resolve nofirmlink"),
    ("disk_logger_open_failed", "disk logger: failed to open output file"),
    ("event_logs_out_of_sync", "out of sync with volume"),
    ("events_after_unmount", "after an unmount request"),
    ("volume_without_logging", "does not support logging"),
    ("client_purge_failed", "FSEventsPurgeEventsForDeviceUpToEventId"),
    ("client_register_failed", "register_with_server: ERROR"),
)
_LOG_LINE = re.compile(r"\[com\.apple\.fsevents:\w+\] (.*)")
_ADD_CLIENT = re.compile(r"fsevent_add_client: no bundle id available for pid (\d+)")


def parse_size(text):
    """Bytes from top's human size: '4032K', '27M', '19G', '0B'; None if not one."""
    text = text.strip().rstrip("+-")
    if not text or text[-1] not in _UNITS:
        return None
    try:
        return int(float(text[:-1]) * _UNITS[text[-1]])
    except ValueError:
        return None


def parse_count(text):
    """An integer from top: '11', '8/1' (threads/running), '130+'; None if not one."""
    text = text.strip().rstrip("+-").split("/")[0]
    return int(text) if text.isdigit() else None


def parse_cpu_time(text):
    """Seconds from ps's cumulative CPU time: '621:52.03', '1-02:03:04'."""
    days, _, rest = text.strip().rpartition("-")
    seconds = 0.0
    for part in rest.split(":"):
        seconds = seconds * 60 + float(part)
    return seconds + 86400 * int(days or 0)


def parse_top(output):
    """The figures from `top -l 1 -pid <pid> -stats TOP_STATS`, as a dict."""
    lines = [line.split() for line in output.splitlines()]
    for header, row in zip(lines, lines[1:]):
        if header[:1] != ["PID"] or len(row) != len(header):
            continue
        values = dict(zip(header, row))
        figures = {
            "phys_footprint_bytes": parse_size(values.get("MEM", "")),
            "compressed_bytes": parse_size(values.get("CMPRS", "")),
            "threads": parse_count(values.get("#TH", "")),
            "ports": parse_count(values.get("#PORTS", "")),
            "page_faults_total": parse_count(values.get("FAULTS", "")),
            "pageins_total": parse_count(values.get("PAGEINS", "")),
            "mach_messages_sent_total": parse_count(values.get("MSGSENT", "")),
            "mach_messages_received_total": parse_count(values.get("MSGRECV", "")),
        }
        return {key: value for key, value in figures.items() if value is not None}
    return {}


def parse_ps(output):
    """Start time, resident bytes and CPU seconds from `ps -o lstart=,rss=,time=`."""
    words = output.split()
    if len(words) != 7:
        return {}
    try:
        started = time.mktime(time.strptime(" ".join(words[:5]), "%a %b %d %H:%M:%S %Y"))
        return {
            "start_time_seconds": int(started),
            "resident_bytes": int(words[5]) * 1024,
            "cpu_seconds_total": parse_cpu_time(words[6]),
        }
    except ValueError:
        return {}


def run_tool(argv):
    """A system tool's output, or '' if it failed; never raises, never hangs."""
    try:
        done = subprocess.run(argv, capture_output=True, text=True, timeout=30,
                              env={"LC_ALL": "C", "PATH": "/usr/bin:/bin"})
    except (OSError, subprocess.SubprocessError):
        return ""
    return done.stdout if done.returncode == 0 else ""


def sample_process(run=run_tool):
    """fseventsd's figures as a dict, or None when it is not running."""
    pids = run(["/usr/bin/pgrep", "-x", "fseventsd"]).split()
    if not pids or not pids[0].isdigit():
        return None
    figures = {"pid": int(pids[0])}
    figures.update(parse_ps(run(["/bin/ps", "-o", "lstart=,rss=,time=", "-p", pids[0]])))
    figures.update(parse_top(run(["/usr/bin/top", "-l", "1", "-pid", pids[0],
                                  "-stats", TOP_STATS])))
    return figures


def process_name(pid, run=run_tool):
    """The command name of a pid, as a label value; 'exited' if it is gone."""
    # ps prints a process that is exiting as "(name)", cut to 16 characters.
    command = os.path.basename(run(["/bin/ps", "-o", "comm=", "-p", str(pid)]).strip().strip("()"))
    return re.sub(r"[^A-Za-z0-9._+-]", "_", command)[:40] or "exited"


class LogFollower:
    """Counts fseventsd's messages in the unified log.

    fseventsd logs "fsevent_add_client: no bundle id available for pid N" for
    every stream a process without a bundle id registers: command-line tools,
    which is what runs on a CI host. Each is counted under the command name
    of that pid, with a bounded set of names. Its errors are counted by kind.
    """

    MAX_NAMES = 30
    MAX_PIDS = 512
    # A process registers its streams within a second or two of each other;
    # after this long the pid may be another process.
    PID_SECONDS = 10

    def __init__(self, lookup=process_name, clock=time.monotonic):
        self.lookup = lookup
        self.clock = clock
        self.lock = threading.Lock()
        self.events = dict({name: 0 for name, _ in LOG_EVENTS}, other=0)
        self.registrations = {}
        self.up = 0
        self._names = {}
        self._child = None

    def handle(self, line):
        """Count one line of `log stream --style compact`."""
        match = _LOG_LINE.search(line)
        if not match:
            return
        message = match.group(1)
        client = _ADD_CLIENT.search(message)
        if client:
            pid, now = client.group(1), self.clock()
            name, seen = self._names.get(pid, (None, 0.0))
            if name is None or now - seen > self.PID_SECONDS:
                if len(self._names) >= self.MAX_PIDS:
                    self._names.clear()
                name = self.lookup(pid)
                self._names[pid] = (name, now)
            with self.lock:
                if name not in self.registrations and len(self.registrations) >= self.MAX_NAMES:
                    name = "other"
                self.registrations[name] = self.registrations.get(name, 0) + 1
            return
        event = next((name for name, phrase in LOG_EVENTS if phrase in message), "other")
        with self.lock:
            self.events[event] += 1

    def run(self):
        while True:
            started = time.monotonic()
            try:
                # The timeout bounds how long a `log stream` can outlive an
                # exporter that was killed without the chance to stop it.
                self._child = child = subprocess.Popen(
                    ["/usr/bin/log", "stream", "--timeout", "1h", "--style", "compact",
                     "--predicate", LOG_PREDICATE],
                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1,
                    errors="replace")
                self.up = 1
                try:
                    for line in child.stdout:
                        self.handle(line)
                finally:
                    child.kill()
                    child.wait()
            except Exception as error:  # Keep the rest of the exporter running.
                print(f"log stream failed: {error!r}", flush=True)
            self.up = 0
            # Straight back after the hourly timeout; slowly if it cannot run.
            time.sleep(1 if time.monotonic() - started > 300 else 30)

    def stop(self):
        child = self._child
        if child is not None and child.poll() is None:
            child.kill()

    def snapshot(self):
        with self.lock:
            return dict(self.events), dict(self.registrations), self.up


class PrefixCounter:
    """Events by path prefix, with a bounded, learned set of prefixes.

    Every event is counted exactly once, under the longest exported prefix of
    the directory it happened in, or under "other". So the counters partition
    the events: a sum over a subtree is a regex match on the label.

    Each /Users/<user> and /Volumes/<volume> is exported the first time an
    event names it (a few at most), so a volume's share is reported however
    small it is. Below those, and elsewhere, prefixes are learned, because
    which directories are busy is the question.
    In each window a prefix is a candidate when it carries `share` of the
    window's events (and at least `min_events`); after `promote_after` such
    windows in a row it is exported, from zero, and stays exported. Events it
    carried before that remain under its exported ancestor, so counters never
    jump and never go backwards. Three rules keep the labels few and stable:

      * a prefix is skipped when children that were already candidates in the
        window before carry nearly all of it: /Users and /Users/x tell
        nothing, the level where the events split does;
      * the children of a directory that has had many distinct children
        (action directories, sandboxes: short-lived names) are never
        exported, and neither is a directory named by a UUID, which is how
        NativeLink names an action's directory; their events stay with the
        parent;
      * at most `max_prefixes` label values exist, ever.
    """

    MAX_ROOTS = 8        # users and volumes exported on first sight
    # One action's directory: gone in seconds or minutes, never worth a label.
    UUID = re.compile(rb"/[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$")
    DOMINANCE = 0.9      # children with this share of a prefix stand in for it
    FANOUT = 48          # distinct children after which a parent's are short-lived
    MAX_CANDIDATES = 20000
    MAX_PARENTS = 2048
    MAX_CACHE = 20000
    MAX_LABEL_BYTES = 160

    def __init__(self, depth=4, max_prefixes=40, share=0.02, min_events=200, promote_after=2):
        self.depth = depth
        self.max_prefixes = max_prefixes
        self.share = share
        self.min_events = min_events
        self.promote_after = promote_after
        self.counts = {OTHER: 0}
        for leaf in LEAVES:
            self.counts[leaf] = 0
        self.total = 0
        self._roots = 0
        self._window_total = 0
        self._candidates = {}
        self._strikes = {}
        self._children = {}
        self._cache = {}

    def _resolve(self, directory):
        """(exported label, deeper candidate prefixes) for a directory."""
        if directory.startswith(DATA_VOLUME) and directory[len(DATA_VOLUME):][:1] in (b"", b"/"):
            directory = directory[len(DATA_VOLUME):]
        parts = directory.split(b"/")[1:]
        limit = 2 + self.depth if parts and parts[0] in DEEP_ROOTS else 3
        prefixes, prefix = [], b""
        for part in parts[:limit]:
            prefix += b"/" + part
            prefixes.append(prefix)
        if limit > 3 and len(prefixes) > 1 and prefixes[1] not in self.counts and (
                self._roots < self.MAX_ROOTS and len(self.counts) < self.max_prefixes
                and len(prefixes[1]) <= self.MAX_LABEL_BYTES):
            # The first event under a user or volume: nothing below it is cached yet.
            self.counts[prefixes[1]] = 0
            self._roots += 1
        label, deeper = OTHER, 0
        for index in range(len(prefixes) - 1, -1, -1):
            if prefixes[index] in self.counts:
                label, deeper = prefixes[index], index + 1
                break
        if label in LEAVES:
            return label, ()
        return label, tuple(p for p in prefixes[deeper:] if len(p) <= self.MAX_LABEL_BYTES)

    def add(self, paths):
        """Count a batch of event paths (bytes)."""
        cache, counts, candidates = self._cache, self.counts, self._candidates
        # Many events share a directory: resolve each directory once a batch.
        for directory, n in collections.Counter([p.rpartition(b"/")[0] for p in paths]).items():
            entry = cache.get(directory)
            if entry is None:
                if len(cache) >= self.MAX_CACHE:
                    cache.clear()
                entry = cache[directory] = self._resolve(directory)
            counts[entry[0]] += n
            for candidate in entry[1]:
                if candidate in candidates:
                    candidates[candidate] += n
                elif len(candidates) < self.MAX_CANDIDATES:
                    candidates[candidate] = n
        self.total += len(paths)
        self._window_total += len(paths)

    def _is_lasting_parent(self, children, parent):
        """False for a high-fan-out parent, and for one the table could not track."""
        return parent in children and len(children[parent]) <= self.FANOUT

    def evaluate(self):
        """Close the window; return the prefixes newly exported."""
        candidates, total = self._candidates, self._window_total
        self._candidates, self._window_total = {}, 0
        children = self._children
        for candidate in candidates:
            parent, _, name = candidate.rpartition(b"/")
            seen = children.get(parent)
            if seen is None:
                if len(children) >= self.MAX_PARENTS:
                    continue
                seen = children[parent] = set()
            if len(seen) <= self.FANOUT:
                seen.add(name)
        if total < self.min_events:
            return []
        threshold = max(self.min_events, self.share * total)
        heavy = {p: n for p, n in candidates.items()
                 if n >= threshold and not self.UUID.search(p)
                 and self._is_lasting_parent(children, p.rpartition(b"/")[0])}
        # What a prefix's lasting children carry. A child seen for the first
        # time does not count: it may be gone by the next window.
        covered = {}
        for prefix, n in heavy.items():
            if prefix in self._strikes:
                parent = prefix.rpartition(b"/")[0]
                covered[parent] = covered.get(parent, 0) + n
        strikes, promoted = {}, []
        for prefix in sorted(heavy, key=lambda p: (-heavy[p], p)):
            if covered.get(prefix, 0) >= self.DOMINANCE * heavy[prefix]:
                continue
            strikes[prefix] = self._strikes.get(prefix, 0) + 1
            if strikes[prefix] >= self.promote_after and len(self.counts) < self.max_prefixes:
                self.counts[prefix] = 0
                promoted.append(prefix)
                del strikes[prefix]
        self._strikes = strikes
        if promoted:
            self._cache.clear()
        return promoted


class EventStream:
    """An FSEvents subscription on "/", delivered on a private dispatch queue.

    macOS only; nothing here is loaded until start(). `on_batch(paths, flags,
    last_event_id)` gets lists of bytes and ints for each delivery.
    """

    _SINCE_NOW = 0xFFFFFFFFFFFFFFFF
    # Per-file events. Without the flag fseventsd reports directories, which
    # measured no cheaper on a CI host (as many events, the same CPU).
    _FILE_EVENTS = 0x10
    _UTF8 = 0x08000100
    _CALLBACK = ctypes.CFUNCTYPE(None, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t,
                                 ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p)
    _api = None

    def __init__(self, on_batch, latency=1.0):
        self._on_batch = on_batch
        self._latency = latency
        self._callback = self._CALLBACK(self._deliver)
        self._stream = None
        self._queue = None
        self.cpu_seconds = 0.0
        self.errors = 0

    @classmethod
    def api(cls):
        if cls._api is None:
            void, char, u32, u64 = ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint32, ctypes.c_uint64
            frameworks = "/System/Library/Frameworks/"
            cf = ctypes.CDLL(frameworks + "CoreFoundation.framework/CoreFoundation")
            cs = ctypes.CDLL(frameworks + "CoreServices.framework/CoreServices")
            system = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
            cf.CFStringCreateWithCString.restype = void
            cf.CFStringCreateWithCString.argtypes = [void, char, u32]
            cf.CFArrayCreate.restype = void
            cf.CFArrayCreate.argtypes = [void, ctypes.POINTER(void), ctypes.c_long, void]
            cf.CFRelease.restype = None
            cf.CFRelease.argtypes = [void]
            cs.FSEventStreamCreate.restype = void
            cs.FSEventStreamCreate.argtypes = [void, cls._CALLBACK, void, void, u64,
                                               ctypes.c_double, u32]
            cs.FSEventStreamSetDispatchQueue.restype = None
            cs.FSEventStreamSetDispatchQueue.argtypes = [void, void]
            cs.FSEventStreamStart.restype = ctypes.c_ubyte
            cs.FSEventStreamStart.argtypes = [void]
            for name in ("FSEventStreamStop", "FSEventStreamInvalidate", "FSEventStreamRelease"):
                getattr(cs, name).restype = None
                getattr(cs, name).argtypes = [void]
            cs.FSEventsGetCurrentEventId.restype = u64
            cs.FSEventsGetCurrentEventId.argtypes = []
            system.dispatch_queue_create.restype = void
            system.dispatch_queue_create.argtypes = [char, void]
            cls._api = (cf, cs, system)
        return cls._api

    @classmethod
    def current_event_id(cls):
        """The newest event id fseventsd has assigned on this host."""
        return cls.api()[1].FSEventsGetCurrentEventId()

    @property
    def running(self):
        return self._stream is not None

    def start(self):
        cf, cs, system = self.api()
        if self._stream is not None:
            return True
        if self._queue is None:
            self._queue = system.dispatch_queue_create(b"com.brianduff.fseventsd-monitor", None)
        root = cf.CFStringCreateWithCString(None, b"/", self._UTF8)
        callbacks = ctypes.addressof(ctypes.c_void_p.in_dll(cf, "kCFTypeArrayCallBacks"))
        paths = cf.CFArrayCreate(None, (ctypes.c_void_p * 1)(root), 1, callbacks)
        stream = cs.FSEventStreamCreate(None, self._callback, None, paths, self._SINCE_NOW,
                                        self._latency, self._FILE_EVENTS)
        cf.CFRelease(paths)
        cf.CFRelease(root)
        if not stream:
            return False
        cs.FSEventStreamSetDispatchQueue(stream, self._queue)
        if not cs.FSEventStreamStart(stream):
            cs.FSEventStreamInvalidate(stream)
            cs.FSEventStreamRelease(stream)
            return False
        self._stream = stream
        return True

    def stop(self):
        stream, self._stream = self._stream, None
        if stream is not None:
            _cf, cs, _system = self.api()
            cs.FSEventStreamStop(stream)
            cs.FSEventStreamInvalidate(stream)
            cs.FSEventStreamRelease(stream)

    def _deliver(self, _stream, _info, count, paths, flags, ids):
        started = time.thread_time()
        try:
            if count:
                self._on_batch((ctypes.c_char_p * count).from_address(paths)[:],
                               (ctypes.c_uint32 * count).from_address(flags)[:],
                               ctypes.c_uint64.from_address(ids + 8 * (count - 1)).value)
        except Exception:  # A ctypes callback must not raise into fseventsd's delivery.
            self.errors += 1
        finally:
            self.cpu_seconds += time.thread_time() - started


class Monitor:
    def __init__(self, config, stream_class=EventStream, sample=sample_process, clock=time.time):
        self._explicit_watchdog_install_paths = bool(
            config and ("watchdog_plist" in config or "watchdog_script" in config)
        )
        self.config = dict(DEFAULTS, **config)
        self.clock = clock
        self.sample = sample
        self.lock = threading.Lock()
        self.prefixes = PrefixCounter(
            depth=self.config["depth"], max_prefixes=self.config["max_prefixes"],
            share=self.config["share"], min_events=self.config["min_events"],
            promote_after=self.config["promote_after"])
        self.kinds = {name: 0 for name, _ in KINDS}
        self.drops = {name: 0 for name, _ in DROPS}
        self.batches = 0
        self.latest_event_id = 0
        self.stream = stream_class(self.on_batch, latency=self.config["latency"])
        self.log = LogFollower()
        self.process = None
        self.current_event_id = None
        self.last_sample = 0.0
        self.throttles = 0
        self.throttled_until = 0.0
        self._stream_cpu = 0.0
        self._stream_cpu_at = clock()
        try:
            self.host_memory = os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES")
        except (ValueError, OSError):
            self.host_memory = 0

    def on_batch(self, paths, flags, last_event_id):
        by_flags = collections.Counter(flags)
        with self.lock:
            self.prefixes.add(paths)
            for value, n in by_flags.items():
                for name, mask in KINDS:
                    if value & mask:
                        self.kinds[name] += n
                if value & 0x7:
                    for name, mask in DROPS:
                        if value & mask:
                            self.drops[name] += n
            self.batches += 1
            self.latest_event_id = last_event_id

    def tick(self):
        """One sample: the fseventsd process, the window's prefixes, the CPU bound."""
        now = self.clock()
        process = self.sample()
        try:
            event_id = self.stream.current_event_id()
        except Exception:
            event_id = None
        with self.lock:
            self.process, self.current_event_id, self.last_sample = process, event_id, now
            promoted = self.prefixes.evaluate()
        for prefix in promoted:
            print(f"exporting prefix {prefix.decode(errors='replace')}", flush=True)
        # Bound what the subscription may cost: a stream this process cannot
        # keep up with would make fseventsd queue events for it.
        cpu, elapsed = self.stream.cpu_seconds, now - self._stream_cpu_at
        if self.stream.running and elapsed > 0 and (
                (cpu - self._stream_cpu) / elapsed > self.config["max_cpu_fraction"]):
            self.stream.stop()
            self.throttles += 1
            self.throttled_until = now + self.config["throttle_seconds"]
            print(f"stream stopped for {self.config['throttle_seconds']}s: handling events "
                  f"took {cpu - self._stream_cpu:.1f}s CPU in {elapsed:.0f}s", flush=True)
        elif self.config["stream"] and not self.stream.running and now >= self.throttled_until:
            try:
                if not self.stream.start():
                    print("FSEventStream did not start; retrying next sample", flush=True)
            except Exception as error:
                print(f"FSEventStream unavailable: {error}", flush=True)
        self._stream_cpu, self._stream_cpu_at = cpu, now

    def run(self):
        while True:
            started = time.monotonic()
            try:
                self.tick()
            except Exception as error:  # Keep sampling whatever one sample hit.
                print(f"sample failed: {error!r}", flush=True)
            time.sleep(max(1.0, self.config["sample_interval"] - (time.monotonic() - started)))

    def clients(self):
        """The root-only collector's latest census, or None if absent or stale."""
        try:
            with open(self.config["clients_file"]) as source:
                census = json.load(source)
            if self.clock() - float(census["timestamp"]) > self.config["clients_max_age"]:
                return None
            census["clients"] = {str(name): {"processes": int(row["processes"]),
                                             "ports": int(row["ports"]),
                                             "queued": int(row.get("queued", 0))}
                                 for name, row in census["clients"].items()}
            return census
        except (OSError, ValueError, KeyError, TypeError):
            return None

    def watchdog_installed(self):
        """True if the root LaunchDaemon plist and script are present on disk."""
        if self._explicit_watchdog_install_paths or (
            self.config["watchdog_file"] == DEFAULTS["watchdog_file"]
        ):
            return (
                os.path.isfile(self.config["watchdog_plist"])
                and os.path.isfile(self.config["watchdog_script"])
            )
        return os.path.isfile(self.config["watchdog_file"])

    def watchdog(self):
        """The root-only watchdog's latest state, or None if absent or unreadable.

        State older than watchdog_max_age is still returned (so last-check age
        stays visible) with rate_limited forced to 0 and stale set.
        """
        try:
            with open(self.config["watchdog_file"]) as source:
                state = json.load(source)
            if not isinstance(state, dict):
                return None
            timestamp = float(state["timestamp"])
            last_action = str(state.get("last_action", ""))
            stale = (
                timestamp <= 0
                or last_action == "init"
                or self.clock() - timestamp > self.config["watchdog_max_age"]
            )
            healthy = (not stale) and last_action != "restart_failed"
            rate_limited = 0 if stale else (1 if int(state.get("rate_limited", 0)) else 0)
            return {
                "timestamp": timestamp,
                "threshold_bytes": int(state["threshold_bytes"]),
                "restarts_total": int(state["restarts_total"]),
                "last_restart_timestamp_seconds": float(state["last_restart_timestamp_seconds"]),
                "rate_limited_total": int(state.get("rate_limited_total", 0)),
                "rate_limited": rate_limited,
                "restart_failures_total": int(state.get("restart_failures_total", 0)),
                "stale": stale,
                "healthy": healthy,
            }
        except (OSError, ValueError, KeyError, TypeError):
            return None

    def metrics(self):
        with self.lock:
            process, event_id, last_sample = self.process, self.current_event_id, self.last_sample
            counts, kinds, drops = dict(self.prefixes.counts), dict(self.kinds), dict(self.drops)
            batches, latest = self.batches, self.latest_event_id
        out = Exposition()
        out.add("fseventsd_up", "gauge", "1 if an fseventsd process was found at the last sample.",
                int(process is not None))
        out.add("fseventsd_monitor_footprint_up", "gauge",
                "1 if the last sample read fseventsd's memory footprint; 0 if top failed or "
                "printed nothing parseable, though fseventsd is running.",
                int(bool(process) and "phys_footprint_bytes" in process))
        for key, kind, help_text in PROCESS_METRICS:
            if process and key in process:
                out.add(f"fseventsd_{key}", kind, help_text, process[key])
        if event_id is not None:
            out.add("fseventsd_event_ids_total", "counter",
                    "Newest FSEvents event id on the host; its rate is the host-wide event volume.",
                    event_id)
        out.add("fseventsd_monitor_last_sample_timestamp_seconds", "gauge",
                "Unix time of the last sample of the fseventsd process.", round(last_sample, 3))
        out.add("fseventsd_monitor_host_memory_bytes", "gauge", "Physical memory of the host.",
                self.host_memory)
        out.add("fseventsd_monitor_stream_up", "gauge",
                "1 if this exporter's FSEventStream is subscribed (0 if disabled or stopped by the CPU bound).",
                int(self.stream.running))
        out.add("fseventsd_monitor_events_total", "counter",
                "Events delivered to this exporter's stream, by longest exported path prefix.",
                {(("prefix", label.decode(errors="replace")),): n
                 for label, n in sorted(counts.items())})
        out.add("fseventsd_monitor_events_by_kind_total", "counter",
                "Events delivered to this exporter's stream, by what changed (an event can be several).",
                {(("kind", name),): n for name, n in kinds.items()})
        out.add("fseventsd_monitor_stream_drops_total", "counter",
                "Events marked as lost before delivery; the event counters undercount by these.",
                {(("reason", name),): n for name, n in drops.items()})
        out.add("fseventsd_monitor_batches_total", "counter",
                "Deliveries from fseventsd to this exporter's stream.", batches)
        out.add("fseventsd_monitor_stream_latest_event_id", "gauge",
                "Event id of the last event delivered to this exporter's stream.", latest)
        out.add("fseventsd_monitor_prefixes", "gauge",
                "Label values of fseventsd_monitor_events_total (bounded by max_prefixes).",
                len(counts))
        events, registrations, following = self.log.snapshot()
        out.add("fseventsd_log_events_total", "counter",
                "Messages from fseventsd in the unified log since the exporter started, by kind.",
                {(("event", name),): n for name, n in events.items()})
        out.add("fseventsd_client_registrations_total", "counter",
                "Event streams registered by processes without a bundle id, by command name.",
                {(("process", name),): n for name, n in sorted(registrations.items())})
        out.add("fseventsd_monitor_log_stream_up", "gauge",
                "1 if the exporter is following fseventsd's messages in the unified log.", following)
        out.add("fseventsd_monitor_throttles_total", "counter",
                "Times the stream was stopped because handling events exceeded the CPU bound.",
                self.throttles)
        out.add("fseventsd_monitor_callback_errors_total", "counter",
                "Deliveries this exporter failed to count.", self.stream.errors)
        out.add("fseventsd_monitor_callback_cpu_seconds_total", "counter",
                "CPU seconds this exporter spent handling event deliveries.",
                round(self.stream.cpu_seconds, 3))
        own, children = (resource.getrusage(who) for who in
                         (resource.RUSAGE_SELF, resource.RUSAGE_CHILDREN))
        out.add("fseventsd_monitor_cpu_seconds_total", "counter",
                "CPU seconds of this exporter, including the ps and top it runs.",
                round(own.ru_utime + own.ru_stime + children.ru_utime + children.ru_stime, 3))
        out.add("fseventsd_monitor_max_resident_bytes", "gauge",
                "Peak resident size of this exporter.", own.ru_maxrss)
        census = self.clients()
        if census:
            ranked = sorted(census["clients"].items(),
                            key=lambda item: (-item[1]["queued"], -item[1]["ports"], item[0]))
            out.add("fseventsd_clients_timestamp_seconds", "gauge",
                    "Unix time of the root-only census of fseventsd's Mach connections.",
                    float(census["timestamp"]))
            for key, help_text in (
                    ("processes", "Processes with a Mach connection to fseventsd, by name (root-only census)."),
                    ("ports", "Mach port rights between fseventsd and a process name (root-only census)."),
                    ("queued", "Messages waiting on ports fseventsd sends to a process name; "
                               "a client that stopped reading its stream keeps a full queue (root-only census).")):
                suffix = "queued_messages" if key == "queued" else key
                out.add(f"fseventsd_client_{suffix}", "gauge", help_text,
                        {(("process", name),): row[key] for name, row in ranked[:MAX_CLIENT_NAMES]})
        wd_installed = self.watchdog_installed()
        wd = self.watchdog()
        out.add("fseventsd_watchdog_installed", "gauge",
                "1 if the root LaunchDaemon plist and watchdog script are installed on this host; 0 if missing.",
                int(wd_installed))
        out.add("fseventsd_watchdog_up", "gauge",
                "1 if the root watchdog is installed and its state file has a fresh healthy check; "
                "0 if uninstalled, missing, corrupt, stale, or in restart_failed state.",
                int(bool(wd_installed and wd and wd["healthy"])))
        if wd:
            out.add("fseventsd_watchdog_restarts_total", "counter",
                    "Times the fseventsd watchdog restarted fseventsd after its footprint exceeded the threshold.",
                    wd["restarts_total"])
            out.add("fseventsd_watchdog_last_restart_timestamp_seconds", "gauge",
                    "Unix time of the last watchdog-initiated fseventsd restart (0 if none).",
                    round(wd["last_restart_timestamp_seconds"], 3))
            out.add("fseventsd_watchdog_rate_limited_total", "counter",
                    "Times the fseventsd watchdog suppressed a restart because the threshold was exceeded again within the rate-limit window.",
                    wd["rate_limited_total"])
            out.add("fseventsd_watchdog_rate_limited", "gauge",
                    "1 if the watchdog's last check saw a threshold breach suppressed by the rate limit; 0 if not, or if the state is stale.",
                    wd["rate_limited"])
            out.add("fseventsd_watchdog_restart_failures_total", "counter",
                    "Times the watchdog tried to restart fseventsd and the restart or recovery verification failed.",
                    wd["restart_failures_total"])
            out.add("fseventsd_watchdog_last_check_timestamp_seconds", "gauge",
                    "Unix time of the last fseventsd watchdog check.",
                    round(wd["timestamp"], 3))
            out.add("fseventsd_watchdog_threshold_bytes", "gauge",
                    "Configured physical footprint threshold in bytes at which the watchdog restarts fseventsd.",
                    wd["threshold_bytes"])
        return out.text()


MAX_CLIENT_NAMES = 40

PROCESS_METRICS = (
    ("pid", "gauge", "Process id of fseventsd."),
    ("start_time_seconds", "gauge", "Unix time fseventsd started; a change is a restart."),
    ("phys_footprint_bytes", "gauge",
     "Physical footprint of fseventsd (top's MEM): resident, compressed and swapped memory it is charged for."),
    ("compressed_bytes", "gauge", "Compressed memory belonging to fseventsd (top's CMPRS)."),
    ("resident_bytes", "gauge", "Resident set size of fseventsd (ps)."),
    ("cpu_seconds_total", "counter", "CPU seconds fseventsd has used since it started."),
    ("threads", "gauge", "Threads in fseventsd."),
    ("ports", "gauge", "Mach ports fseventsd holds; each client stream adds some."),
    ("page_faults_total", "counter", "Page faults fseventsd has taken since it started."),
    ("pageins_total", "counter", "Pages read back in for fseventsd since it started."),
    ("mach_messages_sent_total", "counter",
     "Mach messages fseventsd has sent since it started (it delivers events to clients as messages)."),
    ("mach_messages_received_total", "counter",
     "Mach messages fseventsd has received since it started."),
)


class Exposition:
    """Prometheus text format, with the escaping label values need."""

    def __init__(self):
        self.lines = []

    def add(self, name, kind, help_text, value):
        self.lines += [f"# HELP {name} {help_text}", f"# TYPE {name} {kind}"]
        if not isinstance(value, dict):
            self.lines.append(f"{name} {value}")
            return
        for labels, number in value.items():
            rendered = ",".join(f'{key}="{escape(text)}"' for key, text in labels)
            self.lines.append(f"{name}{{{rendered}}} {number}")

    def text(self):
        return "\n".join(self.lines) + "\n"


def escape(text):
    return text.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def start(config, monitor=None):
    """Start sampling and serving; return (monitor, loopback server)."""
    monitor = monitor or Monitor(config)

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/metrics":
                self.send_error(404)
                return
            body = monitor.metrics().encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; version=0.0.4")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            pass

    port, address = monitor.config["port"], monitor.config["listen_address"]
    loopback = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
    threading.Thread(target=monitor.run, name="sample", daemon=True).start()
    if monitor.config["log_stream"]:
        atexit.register(monitor.log.stop)
        threading.Thread(target=monitor.log.run, name="log-stream", daemon=True).start()

    def serve_address():
        # The Tailscale address may not exist yet at login; loopback already answers.
        while True:
            try:
                server = http.server.ThreadingHTTPServer((address, port), Handler)
            except OSError as error:
                print(f"cannot bind {address}: {error}; retrying", flush=True)
                time.sleep(15)
                continue
            server.serve_forever()

    if address and address != "127.0.0.1":
        threading.Thread(target=serve_address, name="serve-address", daemon=True).start()
    return monitor, loopback


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("config", help="JSON written by install-fseventsd-monitor.py")
    # launchd stops the agent with SIGTERM: exit through atexit, which stops `log stream`.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    with open(parser.parse_args().config) as config_file:
        start(json.load(config_file))[1].serve_forever()
