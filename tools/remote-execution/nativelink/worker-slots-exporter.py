#!/usr/bin/env python3
"""Exposes hub health, worker slots, volume usage, and journal counters to Prometheus.

The NativeLink hub's own metrics omit per-worker slot counts and several
scheduler/store journal fault events; this exporter exposes
them on 127.0.0.1:9108/metrics:
  * Per-worker slots, running actions, paused/draining flags, and connected
    worker counts from the hub's loopback admin API (NL_HUB_ADMIN_LISTEN).
  * Hub-side /status health probe result and latency (polled in a background
    thread so a stalled /status never blocks Prometheus scrapes).
  * Hub journal event counters (store health-probe stat timeouts, kill-ack and
    silence evictions, scheduler Action.timeout events, worker command timeouts,
    action kills, compressed-upload decoded-size errors, and filesystem-store
    ENOSPC write failures) tailed from journalctl on
    nativelink-macos-hub.service.
  * Kernel journal counters (ext4 "directory index full" warnings) tailed from
    journalctl --dmesg; NL_HEALTH_KERNEL_JOURNAL_WATCH=0 turns this off.
  * Store volume size via statvfs. Store events and ages are emitted by
    NativeLink's cache-events patch over the existing OTLP pipeline;
    filesystem renames cannot distinguish LRU removals from duplicate
    uploads or replacements. No recurring directory walk is needed.

Started by the user unit nativelink-worker-slots-exporter.service (the hub it
watches is a system unit). It only reads; it never changes anything on the hub.
"""
import hashlib, json, os, re, socket, subprocess, threading, time, urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

ADMIN = os.environ.get("NL_HUB_ADMIN_LISTEN", "127.0.0.1:50071")
URL = f"http://{ADMIN}/admin/scheduler/MAIN_SCHEDULER/workers"
STATUS_URL = f"http://{ADMIN}/status"
HUB_UNIT = os.environ.get("NL_HUB_UNIT", "nativelink-macos-hub.service")
HUB_HOME = os.environ.get("NL_HUB_HOME") or os.path.dirname(os.path.abspath(__file__))
STATUS_PROBE_INTERVAL_S = max(1, int(os.environ.get("NL_STATUS_PROBE_INTERVAL_S", "15") or 15))
STATUS_PROBE_TIMEOUT_S = max(1, int(os.environ.get("NL_STATUS_PROBE_TIMEOUT_S", "10") or 10))

_HOST_NAME_RE = re.compile(r"[a-z][a-z0-9-]*")
_WORKER_UUID_ID = re.compile(
    r"^([a-z][a-z0-9-]*)-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
)
_WORKER_NAMED_ID = re.compile(r"^([a-z][a-z0-9-]*)-worker-[A-Za-z0-9_]+$")
_WORKER_TOKEN_ID = re.compile(r"^([a-z][a-z0-9-]*)-[0-9a-f]+$")
_WORKER_FALLBACK_ID = re.compile(r"^([a-z][a-z0-9-]*)-[^-]+$")
_JOURNAL_WORKER_ID_RE = re.compile(r'"worker_id"\s*:\s*"([^"]+)"')


def parse_worker_id_host(worker_id):
    if not isinstance(worker_id, str) or not worker_id:
        return None, False
    for pat in (_WORKER_UUID_ID, _WORKER_NAMED_ID):
        m = pat.match(worker_id)
        if m:
            return m.group(1), True
    m = _WORKER_TOKEN_ID.match(worker_id)
    if m:
        return m.group(1), False
    return None, False


def _parse_csv_hosts(raw):
    raw = (raw or "").strip()
    if not raw:
        return frozenset(), True
    seen = set()
    for token in raw.split(","):
        if not _HOST_NAME_RE.fullmatch(token) or token in seen:
            return frozenset(), False
        seen.add(token)
    return frozenset(seen), True


def ephemeral_workers_state():
    """Return (enabled, config_ok) for NL_HEALTH_EPHEMERAL_WORKERS_ENABLED."""
    raw = os.environ.get("NL_HEALTH_EPHEMERAL_WORKERS_ENABLED", "1").strip()
    if raw == "0":
        return False, True
    if raw in ("", "1"):
        return True, True
    return True, False


def fleet_worker_config():
    """Load configured static and approved ephemeral worker identities without hardcoding counts."""
    enabled, switch_ok = ephemeral_workers_state()
    if not enabled:
        return frozenset(), frozenset(), True
    if not switch_ok:
        return frozenset(), frozenset(), False

    static_set, static_ok = _parse_csv_hosts(os.environ.get("NL_HEALTH_STATIC_WORKERS", ""))
    ephemeral_set, eph_ok = _parse_csv_hosts(os.environ.get("NL_HEALTH_EPHEMERAL_WORKERS", ""))
    if not static_ok or not eph_ok:
        return frozenset(), frozenset(), False

    hosts_json_path = os.environ.get("NL_FLEET_HOSTS_JSON", "").strip()
    if hosts_json_path:
        try:
            with open(hosts_json_path, encoding="utf-8") as stream:
                fleet = json.load(stream)
            file_static = set()
            for host in fleet["hosts"]:
                name = host["name"]
                if not isinstance(name, str) or not _HOST_NAME_RE.fullmatch(name) or name in file_static:
                    return frozenset(), frozenset(), False
                file_static.add(name)
            file_ephemeral = set()
            for host in fleet.get("ephemeral_hosts", []):
                name = host.get("name")
                if (
                    not isinstance(name, str)
                    or not _HOST_NAME_RE.fullmatch(name)
                    or name in file_static
                    or name in file_ephemeral
                    or host.get("tier") != "spot"
                ):
                    return frozenset(), frozenset(), False
                file_ephemeral.add(name)
            if static_set and static_set != file_static:
                return frozenset(), frozenset(), False
            if ephemeral_set and ephemeral_set != file_ephemeral:
                return frozenset(), frozenset(), False
            static_set = frozenset(file_static)
            ephemeral_set = frozenset(file_ephemeral)
        except (OSError, ValueError, KeyError, TypeError):
            return frozenset(), frozenset(), False

    if static_set & ephemeral_set:
        return frozenset(), frozenset(), False
    raw_exp = os.environ.get("NL_HEALTH_EXPECTED_WORKERS", "").strip()
    if raw_exp and static_set:
        if not raw_exp.isdigit() or int(raw_exp) != len(static_set):
            return static_set, frozenset(), False
    return static_set, ephemeral_set, True


def expected_workers():
    raw = os.environ.get("NL_HEALTH_EXPECTED_WORKERS", "").strip()
    if raw.isdigit() and int(raw) > 0:
        return int(raw)
    enabled, _ = ephemeral_workers_state()
    if enabled:
        static_set, _, ok = fleet_worker_config()
        if ok and static_set:
            return len(static_set)
    return None


def _extract_host_label(props, wid):
    if "worker-host" in props:
        raw_host = props.get("worker-host")
        if isinstance(raw_host, str) and _HOST_NAME_RE.fullmatch(raw_host):
            return raw_host, raw_host, True
        return "unknown", None, False
    id_host, _ = parse_worker_id_host(wid)
    if id_host:
        return id_host, None, True
    m = _WORKER_FALLBACK_ID.match(wid)
    return (m.group(1) if m else "unknown"), None, True


def render_workers(workers):
    out = [
        "# HELP nativelink_pool_admin_up 1 if the hub's admin API answered.",
        "# TYPE nativelink_pool_admin_up gauge",
        "nativelink_pool_admin_up 1",
    ]
    enabled, _ = ephemeral_workers_state()
    static_set, ephemeral_set, config_ok = fleet_worker_config()
    known_hosts = static_set | ephemeral_set

    rows = {"slots": [], "running": [], "paused": [], "draining": []}
    by_os = {}
    by_tier = {"local": 0, "spot": 0}
    tier_slots = {}
    tier_running = {}
    static_connected = 0
    ephemeral_connected = 0
    unexpected_workers = 0 if config_ok else 1
    seen_static = set()
    seen_ephemeral = set()

    for w in workers:
        props = w.get("platform_properties") or {}
        wid = w.get("id") if isinstance(w.get("id"), str) else ""
        host, prop_host, prop_host_ok = _extract_host_label(props, wid)
        # The operating system the worker declares (OSFamily). The one hub
        # serves macOS and Linux workers and routes on it, so the two are
        # separate pools as far as capacity goes.
        osf = props.get("OSFamily") or "unknown"
        osf = osf if re.fullmatch(r"[a-z0-9_-]+", osf) else "unknown"
        by_os[osf] = by_os.get(osf, 0) + 1
        slots_val = w.get("max_inflight_tasks", 0)
        running_val = w.get("running_actions", 0)
        key = (host, osf)
        rows["slots"].append((key, slots_val))
        rows["running"].append((key, running_val))
        rows["paused"].append((key, 1 if w.get("is_paused") else 0))
        rows["draining"].append((key, 1 if w.get("is_draining") else 0))

        if not enabled:
            static_connected += 1
            continue

        id_host, id_structured = parse_worker_id_host(wid)
        id_mismatch = bool(
            prop_host
            and id_host
            and (id_structured or id_host in known_hosts)
            and id_host != prop_host
        )
        has_tier = "worker_tier" in props
        raw_tier = props.get("worker_tier")

        if not config_ok or not prop_host_ok or id_mismatch:
            unexpected_workers += 1
            continue

        if host in ephemeral_set:
            if (
                prop_host != host
                or id_host != host
                or raw_tier != "spot"
                or host in seen_ephemeral
            ):
                unexpected_workers += 1
                continue
            seen_ephemeral.add(host)
            ephemeral_connected += 1
            by_tier["spot"] += 1
            tier_slots[(osf, "spot")] = tier_slots.get((osf, "spot"), 0) + slots_val
            tier_running[(osf, "spot")] = tier_running.get((osf, "spot"), 0) + running_val
            continue

        if has_tier and raw_tier != "local":
            unexpected_workers += 1
            continue
        if static_set and (host == "unknown" or host not in static_set):
            unexpected_workers += 1
            continue
        if host != "unknown" and host in seen_static:
            unexpected_workers += 1
            continue
        if host != "unknown":
            seen_static.add(host)
        static_connected += 1
        by_tier["local"] += 1
        tier_slots[(osf, "local")] = tier_slots.get((osf, "local"), 0) + slots_val
        tier_running[(osf, "local")] = tier_running.get((osf, "local"), 0) + running_val

    out += [
        "# HELP nativelink_hub_connected_workers Required static workers connected to the hub scheduler.",
        "# TYPE nativelink_hub_connected_workers gauge",
        f"nativelink_hub_connected_workers {static_connected}",
        "# HELP nativelink_hub_total_connected_workers Total workers connected to the hub scheduler across all tiers.",
        "# TYPE nativelink_hub_total_connected_workers gauge",
        f"nativelink_hub_total_connected_workers {len(workers)}",
        "# HELP nativelink_hub_ephemeral_connected_workers Approved ephemeral Spot workers connected to the hub scheduler.",
        "# TYPE nativelink_hub_ephemeral_connected_workers gauge",
        f"nativelink_hub_ephemeral_connected_workers {ephemeral_connected}",
        "# HELP nativelink_hub_unexpected_workers Unknown, tier-mismatched, or duplicate workers connected to the hub scheduler.",
        "# TYPE nativelink_hub_unexpected_workers gauge",
        f"nativelink_hub_unexpected_workers {unexpected_workers}",
        "# HELP nativelink_hub_connected_workers_by_os Workers connected to the hub scheduler, by OSFamily.",
        "# TYPE nativelink_hub_connected_workers_by_os gauge",
    ]
    out += [f'nativelink_hub_connected_workers_by_os{{os="{o}"}} {v}' for o, v in sorted(by_os.items())]
    if enabled:
        out += [
            "# HELP nativelink_hub_connected_workers_by_tier Validated workers connected to the hub scheduler, by worker_tier.",
            "# TYPE nativelink_hub_connected_workers_by_tier gauge",
            f'nativelink_hub_connected_workers_by_tier{{tier="local"}} {by_tier["local"]}',
            f'nativelink_hub_connected_workers_by_tier{{tier="spot"}} {by_tier["spot"]}',
        ]
    exp = expected_workers()
    if exp is not None:
        out += [
            "# HELP nativelink_hub_expected_workers Expected required static workers (NL_HEALTH_EXPECTED_WORKERS from hub.env).",
            "# TYPE nativelink_hub_expected_workers gauge",
            f"nativelink_hub_expected_workers {exp}",
        ]
    for name, help_ in (("slots", "Slots the worker offers (max_inflight_tasks)."),
                        ("running", "Actions the worker is running now."),
                        ("paused", "1 if the worker is paused."),
                        ("draining", "1 if the worker is draining.")):
        metric = {"slots": "nativelink_pool_worker_slots", "running": "nativelink_pool_worker_running_actions",
                  "paused": "nativelink_pool_worker_paused", "draining": "nativelink_pool_worker_draining"}[name]
        out += [f"# HELP {metric} {help_}", f"# TYPE {metric} gauge"]
        totals = {}
        for key, v in rows[name]:
            totals[key] = totals.get(key, 0) + v
        out += [f'{metric}{{host="{h}",os="{o}"}} {v}' for (h, o), v in sorted(totals.items())]
    if enabled and (tier_slots or ephemeral_set):
        if ephemeral_set and ("linux", "spot") not in tier_slots:
            tier_slots[("linux", "spot")] = 0
            tier_running[("linux", "spot")] = 0
        out += [
            "# HELP nativelink_pool_worker_slots_by_tier Validated slots offered, by OSFamily and worker_tier.",
            "# TYPE nativelink_pool_worker_slots_by_tier gauge",
        ]
        out += [
            f'nativelink_pool_worker_slots_by_tier{{os="{o}",tier="{t}"}} {v}'
            for (o, t), v in sorted(tier_slots.items())
        ]
        out += [
            "# HELP nativelink_pool_worker_running_actions_by_tier Validated running actions, by OSFamily and worker_tier.",
            "# TYPE nativelink_pool_worker_running_actions_by_tier gauge",
        ]
        out += [
            f'nativelink_pool_worker_running_actions_by_tier{{os="{o}",tier="{t}"}} {v}'
            for (o, t), v in sorted(tier_running.items())
        ]
    return "\n".join(out) + "\n"

def render():
    try:
        with urllib.request.urlopen(URL, timeout=5) as r:
            workers = json.load(r)
    except Exception:
        out = [
            "# HELP nativelink_pool_admin_up 1 if the hub's admin API answered.",
            "# TYPE nativelink_pool_admin_up gauge",
            "nativelink_pool_admin_up 0",
        ]
        exp = expected_workers()
        if exp is not None:
            out += [
                "# HELP nativelink_hub_expected_workers Expected total workers (NL_HEALTH_EXPECTED_WORKERS from hub.env).",
                "# TYPE nativelink_hub_expected_workers gauge",
                f"nativelink_hub_expected_workers {exp}",
            ]
        return "\n".join(out) + "\n"
    return render_workers(workers)

def cache():
    """Size of the hub's store volume, from the filesystem: cheap, no directory walk."""
    data = os.environ.get("NL_HUB_DATA", "")
    out = []
    try:
        s = os.statvfs(data)
    except Exception:
        return out
    used = (s.f_blocks - s.f_bfree) * s.f_frsize
    for metric, help_, v in (
        ("nativelink_hub_cache_used_bytes", "Bytes in use on the volume that holds the hub's stores.", used),
        ("nativelink_hub_cache_filesystem_bytes", "Size of that volume.", s.f_blocks * s.f_frsize),
        ("nativelink_hub_cache_files", "Inodes used on the whole store volume, including non-cache files.", s.f_files - s.f_ffree),
    ):
        out += [f"# HELP {metric} {help_}", f"# TYPE {metric} gauge", f"{metric} {v}"]
    return out

# The native eviction map owns per-store counters, sizes and ages. Never
# reinterpret unref renames as evictions: losers and replacements unref too.

# ---------------------------------------------------------------------------
# Hub-side /status health probe.
#
# NativeLink's /status handler runs FilesystemStore::check_health (a 2 s stat
# on cas-zstd-{small,large}-content-v1) and returns 503 on timeout without logging the response code.
# Running this probe on a background thread keeps /metrics fast even when
# /status stalls, and records both the result and its wall latency.
# ---------------------------------------------------------------------------
_status_lock = threading.Lock()
_status_st = {
    "probed": False,
    "up": 0,
    "code": 0,
    "duration_s": 0.0,
    "last_ts": 0.0,
    "counts": {"ok": 0, "503": 0, "timeout": 0, "error": 0},
}

def probe_status_once(url=None, timeout=None):
    """Probe the hub's /status endpoint once. Returns (up, http_code, duration_s, outcome)."""
    target = url or STATUS_URL
    tmo = STATUS_PROBE_TIMEOUT_S if timeout is None else timeout
    t0 = time.monotonic()
    try:
        with urllib.request.urlopen(target, timeout=tmo) as r:
            code = getattr(r, "status", 200) or 200
            r.read()
        dur = time.monotonic() - t0
        if code == 200:
            return 1, 200, dur, "ok"
        return 0, code, dur, "503" if code == 503 else "error"
    except urllib.error.HTTPError as e:
        dur = time.monotonic() - t0
        try:
            e.read()
        except Exception:
            pass
        code = int(e.code)
        return 0, code, dur, "503" if code == 503 else "error"
    except (socket.timeout, TimeoutError):
        return 0, 0, time.monotonic() - t0, "timeout"
    except urllib.error.URLError as e:
        dur = time.monotonic() - t0
        reason = getattr(e, "reason", None)
        if isinstance(reason, (socket.timeout, TimeoutError)) or "timed out" in str(reason).lower():
            return 0, 0, dur, "timeout"
        return 0, 0, dur, "error"
    except Exception:
        return 0, 0, time.monotonic() - t0, "error"

def _record_status(up, code, dur, outcome, now=None):
    ts = time.time() if now is None else now
    with _status_lock:
        _status_st["probed"] = True
        _status_st["up"] = up
        _status_st["code"] = code
        _status_st["duration_s"] = dur
        _status_st["last_ts"] = ts
        _status_st["counts"][outcome] = _status_st["counts"].get(outcome, 0) + 1

def _status_probe_loop():
    while True:
        up, code, dur, outcome = probe_status_once()
        _record_status(up, code, dur, outcome)
        time.sleep(STATUS_PROBE_INTERVAL_S)

def status_metrics():
    with _status_lock:
        probed = _status_st["probed"]
        up = _status_st["up"]
        code = _status_st["code"]
        dur = _status_st["duration_s"]
        last_ts = _status_st["last_ts"]
        counts = dict(_status_st["counts"])
    out = []
    if probed:
        for metric, help_, v in (
            ("nativelink_hub_status_up", "1 if the hub-side /status health probe returned HTTP 200.", up),
            ("nativelink_hub_status_http_code", "HTTP status code from the last hub-side /status probe (0 on timeout or connection error).", code),
            ("nativelink_hub_status_duration_seconds", "Wall latency of the last hub-side /status probe in seconds.", round(dur, 6)),
            ("nativelink_hub_status_last_probe_timestamp_seconds", "Unix time of the last hub-side /status probe.", round(last_ts, 3)),
        ):
            out += [f"# HELP {metric} {help_}", f"# TYPE {metric} gauge", f"{metric} {v}"]
    out += [
        "# HELP nativelink_hub_status_probes_total Hub-side /status health probes by outcome since exporter start.",
        "# TYPE nativelink_hub_status_probes_total counter",
    ]
    for outcome in ("ok", "503", "timeout", "error"):
        out.append(f'nativelink_hub_status_probes_total{{outcome="{outcome}"}} {counts.get(outcome, 0)}')
    return out

# ---------------------------------------------------------------------------
# Hub journal event counters.
#
# Tails the hub's JSON journal (NL_LOG=json on nativelink-macos-hub.service)
# with cursor-based JSON journalctl output, resuming after reconnects. Every
# counter starts at 0 at exporter start so Prometheus increase() observes even
# the first occurrence of a rare fault without a cold-series blind spot.
# ---------------------------------------------------------------------------
# The three NativeLink eviction/timeout `"message":"..."` literals below must
# stay in lockstep with hub-health.sh's awk classifier. config_test.sh asserts
# each string appears in both files.
JOURNAL_METRICS = (
    (
        "nativelink_hub_store_health_timeouts_total",
        "FilesystemStore::check_health stat timeouts logged by the hub.",
        re.compile(r"FilesystemStore::check_health: stat timed out"),
    ),
    (
        "nativelink_hub_worker_kill_ack_evictions_total",
        "Workers evicted by the hub for not acknowledging a kill in time.",
        re.compile(r'"message":"Worker did not acknowledge a kill in time, removing from pool"'),
    ),
    (
        "nativelink_hub_worker_silence_evictions_total",
        "Static or unapproved workers evicted by the hub for timing out (silence).",
        re.compile(r'"message":"Worker timed out, removing from pool"'),
    ),
    (
        "nativelink_hub_ephemeral_worker_silence_evictions_total",
        "Approved ephemeral Spot workers evicted by the hub for timing out (silence).",
        None,
    ),
    (
        "nativelink_hub_scheduler_action_timeouts_total",
        "Scheduler Action.timeout events ('Timing out operation') logged by the hub.",
        re.compile(r'"message":"Timing out operation"'),
    ),
    (
        "nativelink_hub_action_kills_total",
        "'Action ended by a kill' events logged by the hub.",
        re.compile(r'"message":"Action ended by a kill"'),
    ),
    (
        "nativelink_hub_command_timeouts_total",
        "'Command timed out on the worker' events logged by the hub.",
        re.compile(r'"message":"Command timed out on the worker'),
    ),
    (
        "nativelink_hub_compressed_upload_decoded_size_errors_total",
        "Compressed-upload decoded-size mismatch errors logged by the hub.",
        re.compile(
            r"Decoded compressed upload size [0-9]+ bytes exceeds digest size"
            r"|decoded output exceeded digest size [0-9]+"
            r"|Decoded size [0-9]+ does not match digest size [0-9]+"
        ),
    ),
    (
        # The filesystem store logs each failed write once ("Failed to rename
        # file" in span filesystem_store_emplace_file); the bytestream server
        # then echoes the same error from its own target. Count only the store
        # line so one failed write is one increment.
        "nativelink_hub_store_enospc_errors_total",
        "Filesystem-store writes that failed with ENOSPC (os error 28) logged by the hub.",
        re.compile(
            r'^(?=.*"target":"nativelink_store::filesystem_store")'
            r"(?=.*No space left on device \(os error 28\))"
        ),
    ),
)

_journal_lock = threading.Lock()
_journal_counts = {name: 0 for name, _, _ in JOURNAL_METRICS}
_journal_watch_up = 0

def _is_approved_ephemeral_eviction(line):
    enabled, switch_ok = ephemeral_workers_state()
    if not enabled or not switch_ok:
        return False
    _, ephemeral_set, config_ok = fleet_worker_config()
    if not config_ok or not ephemeral_set:
        return False
    wid = None
    try:
        parsed = json.loads(line)
        if isinstance(parsed, dict):
            fields = parsed.get("fields")
            if isinstance(fields, dict) and isinstance(fields.get("worker_id"), str):
                wid = fields["worker_id"]
    except (ValueError, TypeError):
        pass
    if wid is None:
        m = _JOURNAL_WORKER_ID_RE.search(line)
        if m:
            wid = m.group(1)
    id_host, _ = parse_worker_id_host(wid)
    return bool(id_host and id_host in ephemeral_set)


def classify_journal_line(line):
    """Return the list of journal counter metric names matched by one log line."""
    matched = []
    for name, _, pat in JOURNAL_METRICS:
        if pat is None or not pat.search(line):
            continue
        if name == "nativelink_hub_worker_silence_evictions_total" and _is_approved_ephemeral_eviction(line):
            matched.append("nativelink_hub_ephemeral_worker_silence_evictions_total")
        else:
            matched.append(name)
    return matched

def normalize_journal_message(value):
    """Turn a journalctl JSON MESSAGE into text for classify_journal_line.

    journalctl --output json encodes fields over 4096 bytes as null unless
    --all is passed, and non-printable fields as arrays of byte values.
    """
    if isinstance(value, str):
        return value
    if isinstance(value, list):
        try:
            return bytes(value).decode("utf-8", "replace")
        except (TypeError, ValueError):
            return ""
    return ""

def record_journal_line(line):
    matched = classify_journal_line(line)
    if matched:
        with _journal_lock:
            for name in matched:
                _journal_counts[name] += 1
    return matched

def _set_journal_watch_up(value):
    global _journal_watch_up
    with _journal_lock:
        _journal_watch_up = value

def _journal_follow_once(cursor):
    """Follow the hub unit's journal, resuming after the last counted entry."""
    base = ["journalctl", "--unit", HUB_UNIT, "--output", "json", "--all", "--no-pager"]
    return _follow_journal(cursor, base, record_journal_line, _set_journal_watch_up)

def _follow_journal(cursor, base, record, set_up):
    """Confirm journal access and resume after the last counted entry.

    record(text) is called for each new entry's MESSAGE; set_up(0|1) reports
    whether the follower is running.
    """
    proc = None
    try:
        # A running journalctl alone does not prove access (it can just print
        # an access warning and wait forever). Require a readable unit entry.
        check = subprocess.run(base + ["--lines=1"], capture_output=True, text=True, timeout=10)
        if check.returncode or check.stderr.strip():
            return cursor
        try:
            entry = json.loads(check.stdout.strip())
        except json.JSONDecodeError:
            return cursor
        if not entry.get("__CURSOR") or "MESSAGE" not in entry:
            return cursor
        if cursor is None:
            cursor = entry["__CURSOR"]
        proc = subprocess.Popen(base + ["--follow", "--no-tail", "--after-cursor", cursor],
                                stdout=subprocess.PIPE, text=True, bufsize=1)
        set_up(1)
        assert proc.stdout is not None
        for line in proc.stdout:
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue
            next_cursor = entry.get("__CURSOR")
            if not next_cursor or next_cursor == cursor:
                continue
            try:
                record(normalize_journal_message(entry.get("MESSAGE", "")))
            except Exception:
                pass
            cursor = next_cursor
    except Exception:
        pass
    finally:
        set_up(0)
        if proc is not None:
            try:
                proc.terminate()
                proc.wait(timeout=2)
            except Exception:
                proc.kill()
                proc.wait()
    return cursor


def _journal_loop():
    cursor = None
    while True:
        cursor = _journal_follow_once(cursor)
        time.sleep(5)

def journal_metrics():
    with _journal_lock:
        up = _journal_watch_up
        counts = dict(_journal_counts)
    out = [
        "# HELP nativelink_hub_journal_watch_up 1 if the journalctl follower on the hub unit is running.",
        "# TYPE nativelink_hub_journal_watch_up gauge",
        f"nativelink_hub_journal_watch_up {up}",
    ]
    for name, help_, _ in JOURNAL_METRICS:
        out += [f"# HELP {name} {help_}", f"# TYPE {name} counter", f"{name} {counts[name]}"]
    return out

# ---------------------------------------------------------------------------
# Kernel journal counters.
#
# Without the ext4 large_dir feature a directory's hash-tree index stops at two
# levels; once a store's flat d2 directory fills it, every new entry fails with
# ENOSPC and the kernel logs "index full, reach max htree level :2". On
# 2026-12-16 that stopped every hub CAS write for about a day. The warning
# names the filesystem, not the unit, so it is read from the kernel journal
# (journalctl --dmesg, current boot). That needs root or the systemd-journal or
# adm group; hub deploy preflight checks it.
# NL_HEALTH_KERNEL_JOURNAL_WATCH=0 (hub.json health_env) turns the follower
# off; it then exports nothing, not even the watch gauge.
# ---------------------------------------------------------------------------
KERNEL_JOURNAL_WATCH = os.environ.get("NL_HEALTH_KERNEL_JOURNAL_WATCH", "1") != "0"
KERNEL_JOURNAL_METRICS = (
    (
        "nativelink_hub_ext4_dir_index_full_total",
        "ext4 'directory index full' kernel warnings (a directory reached its htree limit).",
        re.compile(r"Directory \(ino: [0-9]+\) index full"),
    ),
)

_kernel_journal_counts = {name: 0 for name, _, _ in KERNEL_JOURNAL_METRICS}
_kernel_journal_watch_up = 0

def record_kernel_journal_line(line):
    matched = [name for name, _, pat in KERNEL_JOURNAL_METRICS if pat.search(line)]
    if matched:
        with _journal_lock:
            for name in matched:
                _kernel_journal_counts[name] += 1
    return matched

def _set_kernel_journal_watch_up(value):
    global _kernel_journal_watch_up
    with _journal_lock:
        _kernel_journal_watch_up = value

def _kernel_journal_follow_once(cursor):
    base = ["journalctl", "--dmesg", "--output", "json", "--all", "--no-pager"]
    return _follow_journal(cursor, base, record_kernel_journal_line, _set_kernel_journal_watch_up)

def _kernel_journal_loop():
    cursor = None
    while True:
        cursor = _kernel_journal_follow_once(cursor)
        time.sleep(5)

def kernel_journal_metrics():
    if not KERNEL_JOURNAL_WATCH:
        return []
    with _journal_lock:
        up = _kernel_journal_watch_up
        counts = dict(_kernel_journal_counts)
    out = [
        "# HELP nativelink_hub_kernel_journal_watch_up 1 if the kernel journal follower is running.",
        "# TYPE nativelink_hub_kernel_journal_watch_up gauge",
        f"nativelink_hub_kernel_journal_watch_up {up}",
    ]
    for name, help_, _ in KERNEL_JOURNAL_METRICS:
        out += [f"# HELP {name} {help_}", f"# TYPE {name} counter", f"{name} {counts[name]}"]
    return out

# ---------------------------------------------------------------------------
# Hub running version and release-drift metrics.
#
# Reads the running hub's MainPID and start timestamp via systemctl show (read-
# only), inspects /proc/<pid>/exe (--version and SHA-256, cached per process
# instance), and compares against hub-release-state.json plus the latest
# built/approved release metadata files written by the release pipeline.
# ---------------------------------------------------------------------------
_version_lock = threading.Lock()
_version_cache = {"key": None, "binary_version": "unknown", "binary_sha256": ""}


def _prom_escape(value):
    return str(value).replace("\\", "\\\\").replace('"', '\\"').replace("\n", " ")


def _file_sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def _hub_process_identity():
    try:
        out = subprocess.run(
            ["systemctl", "show", "-p", "MainPID,ExecMainStartTimestamp", HUB_UNIT],
            capture_output=True, text=True, timeout=5,
        ).stdout
    except Exception:
        return 0, ""
    props = {}
    for line in out.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            props[k.strip()] = v.strip()
    pid_str = props.get("MainPID", "0")
    pid = int(pid_str) if pid_str.isdigit() else 0
    return pid, props.get("ExecMainStartTimestamp", "")


def _running_hub_binary_info():
    pid, start_ts = _hub_process_identity()
    exe = f"/proc/{pid}/exe" if pid > 0 and os.path.exists(f"/proc/{pid}/exe") else os.path.join(HUB_HOME, "nativelink")
    if pid > 0:
        cache_key = (pid, start_ts, exe)
    else:
        try:
            st = os.stat(exe)
            cache_key = (0, st.st_mtime_ns, exe)
        except OSError:
            cache_key = (0, 0, exe)
    with _version_lock:
        if _version_cache["key"] == cache_key:
            return _version_cache["binary_version"], _version_cache["binary_sha256"]
    binary_ver = "unknown"
    binary_sha = ""
    ver_ok = False
    sha_ok = False
    try:
        proc = subprocess.run([exe, "--version"], capture_output=True, text=True, timeout=5)
        if proc.returncode == 0 and proc.stdout.strip():
            raw = proc.stdout.strip().splitlines()[0].strip()
            binary_ver = raw[len("nativelink "):] if raw.startswith("nativelink ") else raw
            ver_ok = True
    except Exception:
        pass
    try:
        binary_sha = _file_sha256(exe)
        sha_ok = bool(binary_sha)
    except Exception:
        pass
    if ver_ok and sha_ok:
        with _version_lock:
            _version_cache.update(key=cache_key, binary_version=binary_ver, binary_sha256=binary_sha)
    return binary_ver, binary_sha


def _read_json_file(path):
    try:
        with open(path) as stream:
            data = json.load(stream)
            return data if isinstance(data, dict) else None
    except (OSError, ValueError):
        return None


def version_metrics():
    binary_ver, binary_sha = _running_hub_binary_info()
    state = _read_json_file(os.path.join(HUB_HOME, "hub-release-state.json")) or {}
    state_ver = str(state.get("version") or "")
    state_sha = str(state.get("binary_sha256") or "")
    if state_ver and state_sha and binary_sha and state_sha == binary_sha:
        release_ver = state_ver
        running_build = int(state.get("build_number") or 0)
        deployed_at = int(state.get("deployed_at") or 0)
    else:
        release_ver = "unmanaged"
        running_build = 0
        deployed_at = 0

    out = [
        "# HELP nativelink_hub_version_info Running NativeLink hub binary and release version.",
        "# TYPE nativelink_hub_version_info gauge",
        f'nativelink_hub_version_info{{binary_version="{_prom_escape(binary_ver)}",release_version="{_prom_escape(release_ver)}"}} 1',
        "# HELP nativelink_hub_running_release_build_number Buildkite build number of the running hub release (0 if unmanaged).",
        "# TYPE nativelink_hub_running_release_build_number gauge",
        f"nativelink_hub_running_release_build_number {running_build}",
        "# HELP nativelink_hub_running_release_timestamp_seconds Unix time the running hub release was deployed (0 if unmanaged).",
        "# TYPE nativelink_hub_running_release_timestamp_seconds gauge",
        f"nativelink_hub_running_release_timestamp_seconds {deployed_at}",
    ]

    for kind, label_desc in (
        ("built", "latest NativeLink release built from main"),
        ("approved", "newest approved NativeLink release"),
    ):
        meta = _read_json_file(os.path.join(HUB_HOME, f"release-latest-{kind}.json"))
        if not meta or not meta.get("version"):
            continue
        meta_ver = str(meta["version"])
        meta_bver = str(meta.get("binary_version") or "")
        meta_build = int(meta.get("build_number") or 0)
        meta_ts = int(meta.get("recorded_at") or 0)
        behind = 1 if meta_build > running_build else 0
        behind_since = 0
        if behind:
            history = meta.get("history") if isinstance(meta.get("history"), list) else []
            newer_timestamps = []
            for entry in history:
                if not isinstance(entry, dict):
                    continue
                try:
                    entry_build = int(entry.get("build_number") or 0)
                    entry_ts = int(entry.get("recorded_at") or 0)
                except (TypeError, ValueError):
                    continue
                if entry_build > running_build and entry_ts > 0:
                    newer_timestamps.append(entry_ts)
            if newer_timestamps:
                behind_since = min(newer_timestamps)
            elif meta_ts > 0:
                behind_since = meta_ts
        out += [
            f"# HELP nativelink_hub_latest_{kind}_release_info Metadata for the {label_desc}.",
            f"# TYPE nativelink_hub_latest_{kind}_release_info gauge",
            f'nativelink_hub_latest_{kind}_release_info{{binary_version="{_prom_escape(meta_bver)}",release_version="{_prom_escape(meta_ver)}"}} 1',
            f"# HELP nativelink_hub_latest_{kind}_release_build_number Buildkite build number of the {label_desc}.",
            f"# TYPE nativelink_hub_latest_{kind}_release_build_number gauge",
            f"nativelink_hub_latest_{kind}_release_build_number {meta_build}",
            f"# HELP nativelink_hub_latest_{kind}_release_timestamp_seconds Unix time the {label_desc} was recorded.",
            f"# TYPE nativelink_hub_latest_{kind}_release_timestamp_seconds gauge",
            f"nativelink_hub_latest_{kind}_release_timestamp_seconds {meta_ts}",
            f"# HELP nativelink_hub_version_behind_{kind} 1 if the running hub build is older than the {label_desc}.",
            f"# TYPE nativelink_hub_version_behind_{kind} gauge",
            f"nativelink_hub_version_behind_{kind} {behind}",
            f"# HELP nativelink_hub_version_behind_{kind}_since_timestamp_seconds Unix time the running hub first fell behind the {label_desc} (0 if up to date).",
            f"# TYPE nativelink_hub_version_behind_{kind}_since_timestamp_seconds gauge",
            f"nativelink_hub_version_behind_{kind}_since_timestamp_seconds {behind_since}",
        ]
    return out


class H(BaseHTTPRequestHandler):
    def do_GET(self):
        sections = (cache() + status_metrics() + journal_metrics() + kernel_journal_metrics()
                    + version_metrics())
        body = (render() + "\n".join(sections) + "\n").encode()
        self.send_response(200); self.send_header("Content-Type", "text/plain; version=0.0.4")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass

if __name__ == "__main__":
    threading.Thread(target=_status_probe_loop, name="status-probe", daemon=True).start()
    threading.Thread(target=_journal_loop, name="journal-watch", daemon=True).start()
    if KERNEL_JOURNAL_WATCH:
        threading.Thread(target=_kernel_journal_loop, name="kernel-journal-watch", daemon=True).start()
    HTTPServer(("127.0.0.1", 9108), H).serve_forever()
