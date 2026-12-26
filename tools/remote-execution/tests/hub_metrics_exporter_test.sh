#!/bin/bash
# Unit tests for the NativeLink hub Prometheus exporters:
#   - nativelink/worker-slots-exporter.py (connected workers, /status probe,
#     journal event classification and metric rendering)
#   - nativelink/hub-textfile-metrics.sh (restart state + cgroup memory metrics)
# Note: no bash here-documents (<<) because macOS bash 3.2 creates temp files
# outside TMPDIR, which hermetic_test_wrapper.sh's seatbelt sandbox denies.
set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
dir="${workspace}/tools/remote-execution"
slots_exporter="${dir}/nativelink/worker-slots-exporter.py"
textfile_script="${dir}/nativelink/hub-textfile-metrics.sh"

# ---------------------------------------------------------------------------
# 1. worker-slots-exporter.py: journal parsing, worker counts, /status probe
# ---------------------------------------------------------------------------
python3 -c '
import http.server
import importlib.util
import json
import re
import os
import sys
import threading
import time
import tempfile

path = sys.argv[1]
hosts_json_path = sys.argv[2]
sys.path.insert(0, os.path.dirname(path))
spec = importlib.util.spec_from_file_location("worker_slots_exporter", path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

# --- Connected worker counts ---
os.environ["NL_HEALTH_EXPECTED_WORKERS"] = "10"
workers_payload = [
    {"id": "anaplian-1", "platform_properties": {"OSFamily": "macos"}, "max_inflight_tasks": 12, "running_actions": 4, "is_paused": False, "is_draining": False},
    {"id": "skaffen-2", "platform_properties": {"OSFamily": "macos"}, "max_inflight_tasks": 12, "running_actions": 2, "is_paused": False, "is_draining": False},
    {"id": "headcrash-3", "platform_properties": {"OSFamily": "linux"}, "max_inflight_tasks": 12, "running_actions": 6, "is_paused": False, "is_draining": True},
]
rendered = mod.render_workers(workers_payload)
assert "nativelink_pool_admin_up 1" in rendered, rendered
assert "nativelink_hub_connected_workers 3" in rendered, rendered
assert "nativelink_hub_connected_workers_by_os{os=\"macos\"} 2" in rendered, rendered
assert "nativelink_hub_connected_workers_by_os{os=\"linux\"} 1" in rendered, rendered
assert "nativelink_hub_expected_workers 10" in rendered, rendered

# --- Journal event classification (real 2026-11-27 NativeLink v1.8.6 JSON shapes) ---
def jline(fields, level="WARN"):
    return json.dumps({"timestamp": "2026-11-27T22:22:32.870120Z", "level": level, "fields": fields}, separators=(",", ":"))

def tline(fields, target, span, level="ERROR"):
    return json.dumps({"timestamp": "2026-12-16T05:23:11.004512Z", "level": level, "fields": fields, "target": target, "span": {"name": span}}, separators=(",", ":"))

# Real 2026-12-16 shape: one failed CAS write logs the store line, then the
# bytestream server echoes the same error. Only the store line counts.
enospc_err = "Error { code: Unknown, messages: [\"No space left on device (os error 28)\", \"Failed to rename temp file to final path /mnt/cache/nativelink/cas-zstd-small-content-v1/d2/0a1b-123\"] }"
enospc_store = tline({"message": "Failed to rename file", "err": enospc_err}, "nativelink_store::filesystem_store", "filesystem_store_emplace_file")
enospc_echo = tline({"message": "Write failed", "err": enospc_err}, "nativelink_service::bytestream_server", "write")

samples = [
    (
        jline({"message": "FilesystemStore::check_health: stat timed out", "content_path": "/mnt/cache/nativelink/cas-content", "timeout_secs": 2}),
        ["nativelink_hub_store_health_timeouts_total"],
    ),
    (
        jline({"message": "Worker did not acknowledge a kill in time, removing from pool", "worker_id": "zakalwe-1"}),
        ["nativelink_hub_worker_kill_ack_evictions_total"],
    ),
    (
        jline({"message": "Evicting worker from pool", "reason": "Worker zakalwe-1 did not acknowledge a kill within 60s, removing from pool"}, level="INFO"),
        [],
    ),
    (
        jline({"message": "Worker timed out, removing from pool", "worker_id": "diziet-1"}),
        ["nativelink_hub_worker_silence_evictions_total"],
    ),
    (
        jline({"message": "Timing out operation", "operation_id": "op1", "cause": "exceeded its Action.timeout of 300 seconds"}),
        ["nativelink_hub_scheduler_action_timeouts_total"],
    ),
    (
        jline({"message": "OperationId op1 exceeded its Action.timeout of 300 seconds, issuing a retry"}),
        [],
    ),
    (
        jline({"message": "Action ended by a kill", "worker_id": "rascal-1", "outcome": "KILLED_TIMEOUT"}),
        ["nativelink_hub_action_kills_total"],
    ),
    (
        jline({"message": "Command timed out on the worker; queued again for another worker", "operation_id": "op2"}),
        ["nativelink_hub_command_timeouts_total"],
    ),
    (
        jline({"error": "code: InvalidArgument, message: \"Decoded compressed upload size 12026 bytes exceeds digest size 11876 bytes : In ByteStreamServer::write_compressed\""}, level="ERROR"),
        ["nativelink_hub_compressed_upload_decoded_size_errors_total"],
    ),
    (
        jline({"error": "code: InvalidArgument, message: \"Zstd decode failed in zstd store staging: decoded output exceeded digest size 11876 in zstd store : In ByteStreamServer::write_compressed\""}, level="ERROR"),
        ["nativelink_hub_compressed_upload_decoded_size_errors_total"],
    ),
    (
        jline({"error": "code: InvalidArgument, message: \"Decoded size 1024 does not match digest size 11876 in zstd store : In ByteStreamServer::write_compressed\""}, level="ERROR"),
        ["nativelink_hub_compressed_upload_decoded_size_errors_total"],
    ),
    (
        enospc_store,
        ["nativelink_hub_store_enospc_errors_total"],
    ),
    (
        enospc_echo,
        [],
    ),
    (
        tline({"message": "Failed to rename file", "err": "Error { code: Unknown, messages: [\"Permission denied (os error 13)\"] }"}, "nativelink_store::filesystem_store", "filesystem_store_emplace_file"),
        [],
    ),
    (
        jline({"message": "Worker registered with scheduler"}, level="INFO"),
        [],
    ),
]
for line, expected in samples:
    got = mod.record_journal_line(line)
    assert got == expected, f"line={line!r}: expected {expected}, got {got}"

jtext = "\n".join(mod.journal_metrics())
for metric in (
    "nativelink_hub_store_health_timeouts_total 1",
    "nativelink_hub_worker_kill_ack_evictions_total 1",
    "nativelink_hub_worker_silence_evictions_total 1",
    "nativelink_hub_scheduler_action_timeouts_total 1",
    "nativelink_hub_action_kills_total 1",
    "nativelink_hub_command_timeouts_total 1",
    "nativelink_hub_compressed_upload_decoded_size_errors_total 3",
    "nativelink_hub_store_enospc_errors_total 1",
    "nativelink_hub_journal_watch_up 0",
):
    assert metric in jtext, f"missing {metric!r} in:\n{jtext}"

# --- Kernel journal: ext4 directory index full (real 2026-12-16 messages) ---
index_full = "EXT4-fs warning (device nvme1n1p1): ext4_dx_add_entry:2528: Directory (ino: 174588028) index full, reach max htree level :2"
no_large_dir = "EXT4-fs warning (device nvme1n1p1): ext4_dx_add_entry:2532: Large directory feature is not enabled on this filesystem"
assert mod.record_kernel_journal_line(index_full) == ["nativelink_hub_ext4_dir_index_full_total"]
assert mod.record_kernel_journal_line(no_large_dir) == []
assert mod.record_kernel_journal_line(enospc_store) == []
assert mod.record_journal_line(index_full) == []
ktext = "\n".join(mod.kernel_journal_metrics())
assert "nativelink_hub_ext4_dir_index_full_total 1" in ktext, ktext
assert "nativelink_hub_kernel_journal_watch_up 0" in ktext, ktext

# --- Reconnect resumes the cursor and counts gap events exactly once ---
from unittest.mock import patch
from types import SimpleNamespace
import io

# Volume collection must remain constant work even with millions of blobs.
from pathlib import Path
with patch.object(mod.os, "scandir", side_effect=AssertionError("directory walk")), \
     patch.object(mod.os, "stat", side_effect=AssertionError("per-file stat")), \
     patch.object(mod.os, "statvfs", return_value=SimpleNamespace(
         f_blocks=1000, f_bfree=200, f_frsize=4096, f_files=100, f_ffree=20)):
    lines = mod.cache()
assert "nativelink_hub_cache_used_bytes 3276800" in lines
assert "nativelink_hub_cache_filesystem_bytes 4096000" in lines

assert "nativelink_hub_cache_files 80" in lines
with patch.object(mod.os, "statvfs", side_effect=OSError("unavailable")):
    assert mod.cache() == []
# A fresh successful scrape recovers; failed calls do not serve stale usage.
with patch.object(mod.os, "statvfs", return_value=SimpleNamespace(
        f_blocks=1000, f_bfree=100, f_frsize=4096, f_files=100, f_ffree=10)) as statvfs:
    assert "nativelink_hub_cache_used_bytes 3686400" in mod.cache()
    statvfs.assert_called_once()

def entry(cursor, message):
    return json.dumps({"__CURSOR": cursor, "MESSAGE": message})

baseline = entry("before", "hub started")
fault = entry("gap", samples[0][0])
commands = []
def follow(cmd, **kwargs):
    commands.append(cmd)
    # The first follower exits; an event arrives during its reconnect delay.
    lines = "" if len(commands) == 1 else fault + "\n"
    return SimpleNamespace(stdout=io.StringIO(lines), terminate=lambda: None, wait=lambda **kw: 0)

before = mod._journal_counts["nativelink_hub_store_health_timeouts_total"]
with patch.object(mod.subprocess, "run", return_value=SimpleNamespace(returncode=0, stderr="", stdout=baseline)), patch.object(mod.subprocess, "Popen", side_effect=follow):
    cursor = mod._journal_follow_once(None)
    assert cursor == "before"
    cursor = mod._journal_follow_once(cursor)
    assert cursor == "gap"
    cursor = mod._journal_follow_once(cursor)
assert "--all" in commands[0]
assert "--all" in commands[1]
assert "--no-tail" in commands[1]
assert commands[1][-2:] == ["--after-cursor", "before"]
assert commands[2][-2:] == ["--after-cursor", "gap"]
assert mod._journal_counts["nativelink_hub_store_health_timeouts_total"] == before + 1
with patch.object(mod.subprocess, "run", return_value=SimpleNamespace(returncode=0, stderr="Permission denied", stdout="")), patch.object(mod.subprocess, "Popen") as popen:
    assert mod._journal_follow_once(cursor) == cursor
    popen.assert_not_called()
assert mod._journal_watch_up == 0

# --- Null / byte-array MESSAGE and unparseable lines must not freeze the cursor ---
assert mod.normalize_journal_message("plain") == "plain"
assert mod.normalize_journal_message(None) == ""
assert mod.normalize_journal_message(list(b"hi")) == "hi"
assert mod.normalize_journal_message(12) == ""
assert mod.normalize_journal_message([256]) == ""

def follow_lines(*batches):
    calls = []
    def follow(cmd, **kwargs):
        calls.append(cmd)
        text = batches[len(calls) - 1] if len(calls) <= len(batches) else ""
        return SimpleNamespace(stdout=io.StringIO(text), terminate=lambda: None, wait=lambda **kw: 0)
    return follow, calls

null_entry = json.dumps({"__CURSOR": "c-null", "MESSAGE": None})
kill_entry = json.dumps({"__CURSOR": "c-kill", "MESSAGE": samples[1][0]})
byte_entry = json.dumps({"__CURSOR": "c-bytes", "MESSAGE": list(b"binary\x00junk")})
silence_entry = json.dumps({"__CURSOR": "c-silence", "MESSAGE": samples[3][0]})
decoded_entry = json.dumps({"__CURSOR": "c-decoded", "MESSAGE": samples[8][0]})
malformed = "{not json"
no_cursor = json.dumps({"MESSAGE": samples[1][0]})
access = entry("seed", "hub started")

before_kill = mod._journal_counts["nativelink_hub_worker_kill_ack_evictions_total"]
follow, cmds = follow_lines(null_entry + "\n" + kill_entry + "\n", "")
with patch.object(mod.subprocess, "run", return_value=SimpleNamespace(returncode=0, stderr="", stdout=access)), patch.object(mod.subprocess, "Popen", side_effect=follow):
    cursor = mod._journal_follow_once("seed")
    assert cursor == "c-kill"
    cursor = mod._journal_follow_once(cursor)
    assert cursor == "c-kill"
assert "--all" in cmds[0]
assert cmds[1][-2:] == ["--after-cursor", "c-kill"]
assert mod._journal_counts["nativelink_hub_worker_kill_ack_evictions_total"] == before_kill + 1

before_silence = mod._journal_counts["nativelink_hub_worker_silence_evictions_total"]
follow, cmds = follow_lines(byte_entry + "\n" + silence_entry + "\n", "")
with patch.object(mod.subprocess, "run", return_value=SimpleNamespace(returncode=0, stderr="", stdout=access)), patch.object(mod.subprocess, "Popen", side_effect=follow):
    cursor = mod._journal_follow_once("seed")
    assert cursor == "c-silence"
    cursor = mod._journal_follow_once(cursor)
    assert cursor == "c-silence"
assert mod._journal_counts["nativelink_hub_worker_silence_evictions_total"] == before_silence + 1

before_decoded = mod._journal_counts["nativelink_hub_compressed_upload_decoded_size_errors_total"]
follow, _cmds = follow_lines(malformed + "\n" + no_cursor + "\n" + decoded_entry + "\n")
with patch.object(mod.subprocess, "run", return_value=SimpleNamespace(returncode=0, stderr="", stdout=access)), patch.object(mod.subprocess, "Popen", side_effect=follow):
    cursor = mod._journal_follow_once("seed")
    assert cursor == "c-decoded"
assert mod._journal_counts["nativelink_hub_compressed_upload_decoded_size_errors_total"] == before_decoded + 1

# A classify failure on one entry still advances past its cursor.
def boom(line):
    raise RuntimeError("classify failed")
follow, _cmds = follow_lines(kill_entry + "\n")
with patch.object(mod, "record_journal_line", side_effect=boom), patch.object(mod.subprocess, "run", return_value=SimpleNamespace(returncode=0, stderr="", stdout=access)), patch.object(mod.subprocess, "Popen", side_effect=follow):
    cursor = mod._journal_follow_once("seed")
    assert cursor == "c-kill"

# The kernel follower reads the kernel journal, resumes by cursor, and feeds
# only the kernel counters.
kernel_before = mod._kernel_journal_counts["nativelink_hub_ext4_dir_index_full_total"]
hub_enospc_before = mod._journal_counts["nativelink_hub_store_enospc_errors_total"]
kernel_entries = "\n".join(json.dumps({"__CURSOR": c, "MESSAGE": m}) for c, m in (("k1", index_full), ("k2", no_large_dir), ("k3", enospc_store))) + "\n"
follow, kcmds = follow_lines(kernel_entries, "")
with patch.object(mod.subprocess, "run", return_value=SimpleNamespace(returncode=0, stderr="", stdout=access)) as krun, patch.object(mod.subprocess, "Popen", side_effect=follow):
    cursor = mod._kernel_journal_follow_once(None)
    assert cursor == "k3", cursor
    assert mod._kernel_journal_follow_once(cursor) == "k3"
assert "--dmesg" in krun.call_args[0][0] and "--unit" not in krun.call_args[0][0]
assert "--dmesg" in kcmds[0] and kcmds[0][-2:] == ["--after-cursor", "seed"]
assert kcmds[1][-2:] == ["--after-cursor", "k3"]
assert mod._kernel_journal_counts["nativelink_hub_ext4_dir_index_full_total"] == kernel_before + 1
assert mod._journal_counts["nativelink_hub_store_enospc_errors_total"] == hub_enospc_before
assert mod._kernel_journal_watch_up == 0
with patch.object(mod.subprocess, "run", return_value=SimpleNamespace(returncode=1, stderr="No journal files were opened due to insufficient permissions.", stdout="")), patch.object(mod.subprocess, "Popen") as popen:
    assert mod._kernel_journal_follow_once("k3") == "k3"
    popen.assert_not_called()

# NL_HEALTH_KERNEL_JOURNAL_WATCH=0 turns the kernel follower off: no series at
# all, so the watch gauge cannot read as a monitoring outage.
os.environ["NL_HEALTH_KERNEL_JOURNAL_WATCH"] = "0"
off_spec = importlib.util.spec_from_file_location("worker_slots_exporter_kernel_off", path)
off_mod = importlib.util.module_from_spec(off_spec)
off_spec.loader.exec_module(off_mod)
del os.environ["NL_HEALTH_KERNEL_JOURNAL_WATCH"]
assert off_mod.KERNEL_JOURNAL_WATCH is False
assert off_mod.kernel_journal_metrics() == []
assert mod.KERNEL_JOURNAL_WATCH is True

# --- Hub-side /status probe (200, 503, timeout) ---
mode = {"kind": "200"}

class StubHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if mode["kind"] == "200":
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ok")
        elif mode["kind"] == "503":
            self.send_response(503)
            self.end_headers()
            self.wfile.write(b"unhealthy")
        elif mode["kind"] == "timeout":
            time.sleep(1.5)
            try:
                self.send_response(200)
                self.end_headers()
            except BrokenPipeError:
                pass
    def log_message(self, *a):
        pass

srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), StubHandler)
port = srv.server_address[1]
t = threading.Thread(target=srv.serve_forever, daemon=True)
t.start()
try:
    url = f"http://127.0.0.1:{port}/status"

    up, code, dur, outcome = mod.probe_status_once(url=url, timeout=2)
    assert (up, code, outcome) == (1, 200, "ok") and dur >= 0, (up, code, dur, outcome)
    mod._record_status(up, code, dur, outcome, now=1700000000.0)

    mode["kind"] = "503"
    up, code, dur, outcome = mod.probe_status_once(url=url, timeout=2)
    assert (up, code, outcome) == (0, 503, "503") and dur >= 0, (up, code, dur, outcome)
    mod._record_status(up, code, dur, outcome, now=1700000015.0)

    mode["kind"] = "timeout"
    up, code, dur, outcome = mod.probe_status_once(url=url, timeout=0.2)
    assert (up, code, outcome) == (0, 0, "timeout") and dur >= 0.15, (up, code, dur, outcome)
    mod._record_status(up, code, dur, outcome, now=1700000030.0)

    stext = "\n".join(mod.status_metrics())
    for expected in (
        "nativelink_hub_status_up 0",
        "nativelink_hub_status_http_code 0",
        "nativelink_hub_status_probes_total{outcome=\"ok\"} 1",
        "nativelink_hub_status_probes_total{outcome=\"503\"} 1",
        "nativelink_hub_status_probes_total{outcome=\"timeout\"} 1",
        "nativelink_hub_status_probes_total{outcome=\"error\"} 0",
    ):
        assert expected in stext, f"missing {expected!r} in:\n{stext}"
finally:
    srv.shutdown()
    srv.server_close()

# --- Running hub version & release-drift metrics ---
import hashlib
with tempfile.TemporaryDirectory() as vtmp:
    vroot = Path(vtmp)
    fake_bin = vroot / "nativelink"
    fake_bin.write_text("#!/bin/sh\necho nativelink 9.8.7+spinyfin.012345abcdef\n")
    fake_bin.chmod(0o755)
    bin_sha = hashlib.sha256(fake_bin.read_bytes()).hexdigest()
    (vroot / "hub-release-state.json").write_text(json.dumps({
        "version": "36603-" + "a" * 40,
        "build_number": 36603,
        "binary_sha256": bin_sha,
        "deployed_at": 1797000000,
    }))
    (vroot / "release-latest-built.json").write_text(json.dumps({
        "version": "36700-" + "b" * 40,
        "build_number": 36700,
        "binary_version": "9.8.7+spinyfin.012345abcdef",
        "recorded_at": 1797090000,
        "history": [
            {"build_number": 36603, "recorded_at": 1797000000},
            {"build_number": 36610, "recorded_at": 1797010000},
            {"build_number": 36650, "recorded_at": 1797050000},
            {"build_number": 36700, "recorded_at": 1797090000},
        ],
    }))
    (vroot / "release-latest-approved.json").write_text(json.dumps({
        "version": "36603-" + "a" * 40,
        "build_number": 36603,
        "binary_version": "9.8.7+spinyfin.012345abcdef",
        "recorded_at": 1797000000,
        "history": [
            {"build_number": 36603, "recorded_at": 1797000000},
        ],
    }))
    mod._version_cache["key"] = None
    with patch.object(mod, "HUB_HOME", str(vroot)), \
         patch.object(mod, "_hub_process_identity", return_value=(0, "")):
        vtext = "\n".join(mod.version_metrics())
    for expected in (
        "nativelink_hub_version_info{binary_version=\"9.8.7+spinyfin.012345abcdef\",release_version=\"36603-" + "a" * 40 + "\"} 1",
        "nativelink_hub_running_release_build_number 36603",
        "nativelink_hub_running_release_timestamp_seconds 1797000000",
        "nativelink_hub_latest_built_release_build_number 36700",
        "nativelink_hub_latest_built_release_timestamp_seconds 1797090000",
        "nativelink_hub_version_behind_built 1",
        # Drift clock must age from the oldest newer release (36610), not the newest (36700).
        "nativelink_hub_version_behind_built_since_timestamp_seconds 1797010000",
        "nativelink_hub_latest_approved_release_build_number 36603",
        "nativelink_hub_version_behind_approved 0",
        "nativelink_hub_version_behind_approved_since_timestamp_seconds 0",
    ):
        assert expected in vtext, f"missing {expected!r} in:\n{vtext}"

    # When another newer release arrives while hub stays on 36603, behind_since does not reset.
    (vroot / "release-latest-built.json").write_text(json.dumps({
        "version": "36720-" + "c" * 40,
        "build_number": 36720,
        "binary_version": "9.8.7+spinyfin.012345abcdef",
        "recorded_at": 1797120000,
        "history": [
            {"build_number": 36603, "recorded_at": 1797000000},
            {"build_number": 36610, "recorded_at": 1797010000},
            {"build_number": 36650, "recorded_at": 1797050000},
            {"build_number": 36700, "recorded_at": 1797090000},
            {"build_number": 36720, "recorded_at": 1797120000},
        ],
    }))
    with patch.object(mod, "HUB_HOME", str(vroot)), \
         patch.object(mod, "_hub_process_identity", return_value=(0, "")):
        vtext2 = "\n".join(mod.version_metrics())
    assert "nativelink_hub_version_behind_built_since_timestamp_seconds 1797010000" in vtext2, vtext2

    # When hub catches up to 36720, behind_since resets to 0.
    (vroot / "hub-release-state.json").write_text(json.dumps({
        "version": "36720-" + "c" * 40,
        "build_number": 36720,
        "binary_sha256": bin_sha,
        "deployed_at": 1797130000,
    }))
    with patch.object(mod, "HUB_HOME", str(vroot)), \
         patch.object(mod, "_hub_process_identity", return_value=(0, "")):
        vtext3 = "\n".join(mod.version_metrics())
    assert "nativelink_hub_version_behind_built 0" in vtext3, vtext3
    assert "nativelink_hub_version_behind_built_since_timestamp_seconds 0" in vtext3, vtext3

    # Transient --version or SHA-256 failure must NOT be cached for the life of the process.
    mod._version_cache["key"] = None
    with patch.object(mod, "HUB_HOME", str(vroot)), \
         patch.object(mod, "_hub_process_identity", return_value=(0, "")), \
         patch.object(mod, "_file_sha256", side_effect=OSError("transient")):
        ver_fail, sha_fail = mod._running_hub_binary_info()
    assert sha_fail == "", sha_fail
    assert mod._version_cache["key"] is None, mod._version_cache
    with patch.object(mod, "HUB_HOME", str(vroot)), \
         patch.object(mod, "_hub_process_identity", return_value=(0, "")):
        ver_ok, sha_ok = mod._running_hub_binary_info()
    assert ver_ok == "9.8.7+spinyfin.012345abcdef" and sha_ok == bin_sha, (ver_ok, sha_ok)
    assert mod._version_cache["key"] is not None

    # When running binary SHA differs from hub-release-state.json (e.g. a legacy
    # patched binary during transition), report unmanaged (build 0).
    fake_bin.write_text("#!/bin/sh\necho nativelink 1.8.6+zstd-at-rest.size-partitioning\n")
    mod._version_cache["key"] = None
    with patch.object(mod, "HUB_HOME", str(vroot)), \
         patch.object(mod, "_hub_process_identity", return_value=(0, "")):
        utext = "\n".join(mod.version_metrics())
    for expected in (
        "nativelink_hub_version_info{binary_version=\"1.8.6+zstd-at-rest.size-partitioning\",release_version=\"unmanaged\"} 1",
        "nativelink_hub_running_release_build_number 0",
        "nativelink_hub_version_behind_approved 1",
        "nativelink_hub_version_behind_approved_since_timestamp_seconds 1797000000",
        "nativelink_hub_version_behind_built 1",
        "nativelink_hub_version_behind_built_since_timestamp_seconds 1797000000",
    ):
        assert expected in utext, f"missing {expected!r} in:\n{utext}"

# --- Ephemeral Spot worker fleet partitioning, naming reconciliation, journal evictions, and rollback ---
fleet_doc = json.loads(Path(hosts_json_path).read_text())
fleet_hosts = fleet_doc["hosts"]
static_names = sorted(h["name"] for h in fleet_hosts)
static_count = len(fleet_hosts)
macos_slots = sum(h["slots"] for h in fleet_hosts if h["platform"].startswith("darwin"))
linux_slots = sum(h["slots"] for h in fleet_hosts if not h["platform"].startswith("darwin"))

def make_static_worker(h, idx, tier=None):
    osf = "macos" if h["platform"].startswith("darwin") else "linux"
    hname = h["name"]
    props = {"OSFamily": osf, "cpu_count": str(h["slots"]), "worker-host": hname}
    if tier is not None:
        props["worker_tier"] = tier
    return {
        "id": f"{hname}-{idx:08x}-5c8d-6b6c-929e-f6eb2520d280",
        "platform_properties": props,
        "max_inflight_tasks": h["slots"],
        "running_actions": 1,
        "is_paused": False,
        "is_draining": False,
    }

def make_spot_worker(name, idx=101, slots=16, running=3, tier="spot", osf="linux", wid=None, include_host=True):
    props = {"OSFamily": osf, "cpu_count": str(slots)}
    if include_host:
        props["worker-host"] = name
    if tier is not None:
        props["worker_tier"] = tier
    return {
        "id": wid if wid is not None else f"{name}-{idx:08x}-5c8d-6b6c-929e-f6eb2520d280",
        "platform_properties": props,
        "max_inflight_tasks": slots,
        "running_actions": running,
        "is_paused": False,
        "is_draining": False,
    }

env_backup = dict(os.environ)
try:
    os.environ["NL_HEALTH_EXPECTED_WORKERS"] = str(static_count)
    os.environ["NL_HEALTH_STATIC_WORKERS"] = ",".join(static_names)
    os.environ["NL_HEALTH_EPHEMERAL_WORKERS"] = "az-spot-1,az-spot-2"
    os.environ.pop("NL_HEALTH_EPHEMERAL_WORKERS_ENABLED", None)

    # 1. Full static fleet alone (mixed legacy & local tier payloads).
    static_payload = [
        make_static_worker(h, i + 1, tier=("local" if i % 2 == 0 else None))
        for i, h in enumerate(fleet_hosts)
    ]
    r_static = mod.render_workers(static_payload)
    assert f"nativelink_hub_connected_workers {static_count}\n" in r_static, r_static
    assert f"nativelink_hub_total_connected_workers {static_count}\n" in r_static, r_static
    assert "nativelink_hub_ephemeral_connected_workers 0\n" in r_static, r_static
    assert "nativelink_hub_unexpected_workers 0\n" in r_static, r_static
    assert f"nativelink_hub_expected_workers {static_count}\n" in r_static, r_static
    assert "Expected required static workers" in r_static, r_static
    assert "Expected total workers" not in r_static, r_static
    assert f"nativelink_pool_worker_slots_by_tier{{os=\"macos\",tier=\"local\"}} {macos_slots}\n" in r_static, r_static
    assert f"nativelink_pool_worker_slots_by_tier{{os=\"linux\",tier=\"local\"}} {linux_slots}\n" in r_static, r_static
    assert "nativelink_pool_worker_slots_by_tier{os=\"linux\",tier=\"spot\"}" not in r_static, r_static

    # 2. Full static fleet + az-spot-1 and az-spot-2: distinct host labels, Spot slots visible,
    #    static connected count stays at static_count (never inflated).
    spot1 = make_spot_worker("az-spot-1", idx=101, slots=16, running=4)
    spot2 = make_spot_worker("az-spot-2", idx=102, slots=16, running=2)
    r_both = mod.render_workers(static_payload + [spot1, spot2])
    assert f"nativelink_hub_connected_workers {static_count}\n" in r_both, r_both
    assert f"nativelink_hub_total_connected_workers {static_count + 2}\n" in r_both, r_both
    assert "nativelink_hub_ephemeral_connected_workers 2\n" in r_both, r_both
    assert "nativelink_hub_unexpected_workers 0\n" in r_both, r_both
    assert f"nativelink_hub_connected_workers_by_tier{{tier=\"local\"}} {static_count}\n" in r_both, r_both
    assert "nativelink_hub_connected_workers_by_tier{tier=\"spot\"} 2\n" in r_both, r_both
    assert "nativelink_pool_worker_slots{host=\"az-spot-1\",os=\"linux\"} 16\n" in r_both, r_both
    assert "nativelink_pool_worker_slots{host=\"az-spot-2\",os=\"linux\"} 16\n" in r_both, r_both
    assert "host=\"az\"" not in r_both and "host=\"unknown\"" not in r_both, r_both
    assert "nativelink_pool_worker_slots_by_tier{os=\"linux\",tier=\"spot\"} 32\n" in r_both, r_both
    assert "nativelink_pool_worker_running_actions_by_tier{os=\"linux\",tier=\"spot\"} 6\n" in r_both, r_both

    # Single-word onboarding names (azurespotalpha, azurespotbravo) and ID-fallback payloads
    # without worker-host also resolve distinct host names cleanly.
    r_names = mod.render_workers([
        {"id": "az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280", "max_inflight_tasks": 16,
         "running_actions": 1, "is_paused": False, "is_draining": False,
         "platform_properties": {"OSFamily": "linux"}},
        {"id": "azurespotalpha-1111", "max_inflight_tasks": 16,
         "running_actions": 0, "is_paused": False, "is_draining": False,
         "platform_properties": {"OSFamily": "linux"}},
    ])
    assert "nativelink_pool_worker_slots{host=\"az-spot-1\",os=\"linux\"} 16\n" in r_names, r_names
    assert "nativelink_pool_worker_slots{host=\"azurespotalpha\",os=\"linux\"} 16\n" in r_names, r_names

    # 3. Scale-in back to 1 then 0 Spot workers drops Spot metrics cleanly to 0.
    r_one = mod.render_workers(static_payload + [spot1])
    assert "nativelink_hub_ephemeral_connected_workers 1\n" in r_one, r_one
    assert "nativelink_pool_worker_slots_by_tier{os=\"linux\",tier=\"spot\"} 16\n" in r_one, r_one
    r_zero = mod.render_workers(static_payload)
    assert "nativelink_hub_ephemeral_connected_workers 0\n" in r_zero, r_zero
    assert "nativelink_pool_worker_slots_by_tier{os=\"linux\",tier=\"spot\"}" not in r_zero, r_zero

    # 4. Loss of 1 static worker while 1 or 2 Spot workers keep total connected count
    #    at static_count or static_count + 1: static connected count drops by 1.
    without_empiricist = [
        w for w in static_payload if w["platform_properties"]["worker-host"] != "empiricist"
    ]
    for extra in ([spot1], [spot1, spot2]):
        r_masked = mod.render_workers(without_empiricist + extra)
        assert f"nativelink_hub_connected_workers {static_count - 1}\n" in r_masked, r_masked
        assert f"nativelink_hub_total_connected_workers {static_count - 1 + len(extra)}\n" in r_masked, r_masked
        assert f"nativelink_hub_ephemeral_connected_workers {len(extra)}\n" in r_masked, r_masked

    # 5. Unknown, unapproved-prefix, tier-mismatched, ID-mismatched, and duplicate workers
    #    increment nativelink_hub_unexpected_workers and never inflate static count.
    for bad_extra in (
        [make_spot_worker("az-spot-3", idx=201, tier="spot")],
        [make_spot_worker("az-spot-1", idx=202, tier=None)],
        [make_spot_worker("az-spot-1", idx=203, tier="local")],
        [make_spot_worker("rogue-box", idx=204, tier=None)],
        [make_spot_worker("az-spot-1", idx=205, wid="rogue-00000001-5c8d-6b6c-929e-f6eb2520d280")],
        [spot1, make_spot_worker("az-spot-1", idx=206)],
        [make_static_worker(fleet_hosts[0], 207)],
    ):
        r_bad = mod.render_workers(without_empiricist + bad_extra)
        assert f"nativelink_hub_connected_workers {static_count - 1}\n" in r_bad, r_bad
        assert "nativelink_hub_unexpected_workers 1\n" in r_bad, r_bad

    # Static host misconfigured with worker_tier=spot is rejected from static_connected.
    mislabelled_static = without_empiricist + [
        make_static_worker(next(h for h in fleet_hosts if h["name"] == "empiricist"), 208, tier="spot")
    ]
    r_mis = mod.render_workers(mislabelled_static)
    assert f"nativelink_hub_connected_workers {static_count - 1}\n" in r_mis, r_mis
    assert "nativelink_hub_unexpected_workers 1\n" in r_mis, r_mis

    # 5b. Exercise the real hosts.json ephemeral_hosts entry: horza is optional
    #     capacity and the unexpected-worker alert stays at zero. A missing
    #     static worker still drops the required count, and an unlisted Spot VM
    #     is unexpected.
    ephemeral_hosts = sorted(fleet_doc.get("ephemeral_hosts", []), key=lambda h: h["name"])
    horza_spec = next(h for h in ephemeral_hosts if h["name"] == "horza")
    horza_slots = horza_spec["slots"]
    ephemeral_names = [h["name"] for h in ephemeral_hosts]
    ephemeral_specs = [
        ":".join(str(x) for x in ([h["name"], h["platform"], h["slots"]] if "slots" in h else [h["name"], h["platform"]]))
        for h in ephemeral_hosts
    ]
    os.environ["NL_HEALTH_EXPECTED_WORKERS"] = str(static_count)
    os.environ["NL_HEALTH_STATIC_WORKERS"] = ",".join(static_names)
    os.environ["NL_HEALTH_EPHEMERAL_WORKERS"] = ",".join(ephemeral_names)
    os.environ["NL_HEALTH_EPHEMERAL_SPECS"] = ",".join(ephemeral_specs)
    horza = make_spot_worker("horza", idx=405, slots=horza_slots, running=2)
    r_horza = mod.render_workers(static_payload + [horza])
    assert f"nativelink_hub_connected_workers {static_count}\n" in r_horza, r_horza
    assert f"nativelink_hub_total_connected_workers {static_count + 1}\n" in r_horza, r_horza
    assert "nativelink_hub_ephemeral_connected_workers 1\n" in r_horza, r_horza
    assert "nativelink_hub_unexpected_workers 0\n" in r_horza, r_horza
    assert f"nativelink_pool_worker_slots{{host=\"horza\",os=\"linux\"}} {horza_slots}\n" in r_horza, r_horza
    r_horza_absent = mod.render_workers(static_payload)
    assert "nativelink_hub_ephemeral_connected_workers 0\n" in r_horza_absent, r_horza_absent
    assert "nativelink_hub_unexpected_workers 0\n" in r_horza_absent, r_horza_absent
    r_horza_missing_static = mod.render_workers(without_empiricist + [horza])
    assert f"nativelink_hub_connected_workers {static_count - 1}\n" in r_horza_missing_static, r_horza_missing_static
    assert f"nativelink_hub_total_connected_workers {static_count}\n" in r_horza_missing_static, r_horza_missing_static
    assert "nativelink_hub_unexpected_workers 0\n" in r_horza_missing_static, r_horza_missing_static
    r_unlisted_balveda = mod.render_workers(
        static_payload + [make_spot_worker("balveda", idx=406, slots=8)]
    )
    assert "nativelink_hub_ephemeral_connected_workers 0\n" in r_unlisted_balveda, r_unlisted_balveda
    assert "nativelink_hub_unexpected_workers 1\n" in r_unlisted_balveda, r_unlisted_balveda

    # A worker reconnecting at eight slots before hub.env is rolled out is drift.
    os.environ["NL_HEALTH_EPHEMERAL_SPECS"] = "horza:linux-x86_64:16"
    r_old_hub = mod.render_workers(static_payload + [horza])
    assert "nativelink_hub_unexpected_workers 1\n" in r_old_hub, r_old_hub
    assert "nativelink_hub_ephemeral_connected_workers 0\n" in r_old_hub, r_old_hub

    # 6. NL_HEALTH_EPHEMERAL_SPECS (rendered into hub.env) enforces OSFamily,
    #    slot drift, and seeded (os, spot)=0 series.
    os.environ["NL_HEALTH_EXPECTED_WORKERS"] = str(static_count)
    os.environ["NL_HEALTH_STATIC_WORKERS"] = ",".join(static_names)
    os.environ["NL_HEALTH_EPHEMERAL_WORKERS"] = "az-spot-1,az-spot-2"
    os.environ["NL_HEALTH_EPHEMERAL_SPECS"] = "az-spot-1:linux-x86_64:16,az-spot-2:linux-x86_64:16"
    r_spec_static = mod.render_workers(static_payload)
    assert "nativelink_pool_worker_slots_by_tier{os=\"linux\",tier=\"spot\"} 0\n" in r_spec_static, r_spec_static
    r_spec_wrong_os = mod.render_workers(static_payload + [make_spot_worker("az-spot-1", idx=403, osf="macos")])
    assert "nativelink_hub_unexpected_workers 1\n" in r_spec_wrong_os, r_spec_wrong_os
    assert "nativelink_hub_ephemeral_connected_workers 0\n" in r_spec_wrong_os, r_spec_wrong_os
    r_spec_slot_drift = mod.render_workers(static_payload + [make_spot_worker("az-spot-1", idx=404, slots=8)])
    assert "nativelink_hub_unexpected_workers 1\n" in r_spec_slot_drift, r_spec_slot_drift
    assert "nativelink_hub_ephemeral_connected_workers 0\n" in r_spec_slot_drift, r_spec_slot_drift
    os.environ["NL_HEALTH_EPHEMERAL_SPECS"] = "az-spot-1:linux-x86_64:16,az-spot-3:linux-x86_64:16"
    r_spec_mismatch = mod.render_workers(static_payload + [spot1])
    assert "nativelink_hub_unexpected_workers 0\n" not in r_spec_mismatch, r_spec_mismatch
    os.environ.pop("NL_HEALTH_EPHEMERAL_SPECS", None)

    # Empty static list with an ephemeral list is config_ok=False.
    os.environ["NL_HEALTH_EXPECTED_WORKERS"] = str(static_count)
    os.environ["NL_HEALTH_STATIC_WORKERS"] = ""
    os.environ["NL_HEALTH_EPHEMERAL_WORKERS"] = "az-spot-1,az-spot-2"
    r_empty_static = mod.render_workers(static_payload + [spot1])
    assert "nativelink_hub_unexpected_workers " in r_empty_static
    assert not r_empty_static.endswith("nativelink_hub_unexpected_workers 0\n") and \
        "nativelink_hub_unexpected_workers 0\n" not in r_empty_static, r_empty_static

    # 7. Journal silence eviction partitioning uses exact validated worker IDs,
    #    never a host-prefix match. Record IDs from a connected scrape first.
    os.environ["NL_HEALTH_EXPECTED_WORKERS"] = str(static_count)
    os.environ["NL_HEALTH_STATIC_WORKERS"] = ",".join(static_names)
    os.environ["NL_HEALTH_EPHEMERAL_WORKERS"] = "az-spot-1,az-spot-2"
    os.environ.pop("NL_HEALTH_EPHEMERAL_WORKERS_ENABLED", None)
    mod._validated_ephemeral_ids.clear()
    mod.render_workers(static_payload + [spot1, spot2])
    assert mod.classify_journal_line(
        jline({"message": "Worker timed out, removing from pool",
               "worker_id": spot1["id"]})
    ) == ["nativelink_hub_ephemeral_worker_silence_evictions_total"]
    assert mod.classify_journal_line(
        jline({"message": "Worker timed out, removing from pool",
               "worker_id": "az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"})
    ) == ["nativelink_hub_worker_silence_evictions_total"]
    assert mod.classify_journal_line(
        jline({"message": "Worker timed out, removing from pool",
               "worker_id": "az-spot-9-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"})
    ) == ["nativelink_hub_worker_silence_evictions_total"]
    assert mod.classify_journal_line(
        jline({"message": "Worker did not acknowledge a kill in time, removing from pool",
               "worker_id": spot1["id"]})
    ) == ["nativelink_hub_worker_kill_ack_evictions_total"]

    # Approved-name workers that never validated (missing tier) stay on the primary counter.
    mod._validated_ephemeral_ids.clear()
    missing_tier = make_spot_worker("az-spot-1", idx=301, tier=None)
    r_missing_tier = mod.render_workers(static_payload + [missing_tier])
    assert "nativelink_hub_unexpected_workers 1\n" in r_missing_tier, r_missing_tier
    assert mod.classify_journal_line(
        jline({"message": "Worker timed out, removing from pool",
               "worker_id": missing_tier["id"]})
    ) == ["nativelink_hub_worker_silence_evictions_total"]

    # 8. Runtime rollback switch NL_HEALTH_EPHEMERAL_WORKERS_ENABLED=0 restores prior behavior.
    os.environ["NL_HEALTH_EPHEMERAL_WORKERS_ENABLED"] = "0"
    r_rb = mod.render_workers(without_empiricist + [spot1])
    assert f"nativelink_hub_connected_workers {static_count}\n" in r_rb, r_rb
    assert mod.classify_journal_line(
        jline({"message": "Worker timed out, removing from pool",
               "worker_id": "az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"})
    ) == ["nativelink_hub_worker_silence_evictions_total"]
finally:
    os.environ.clear()
    os.environ.update(env_backup)

print("worker-slots-exporter unit tests ok")
' "$slots_exporter" "$dir/nativelink/release/hosts.json"

# ---------------------------------------------------------------------------
# 2. hub-textfile-metrics.sh: restart state + cgroup memory metrics
# ---------------------------------------------------------------------------
stub_bin="${TEST_TMPDIR:?}/bin"
out_dir="${TEST_TMPDIR:?}/textfile"
mkdir -p "$stub_bin" "$out_dir"

printf '%s\n' \
  '#!/bin/bash' \
  'printf "%s\n" "NRestarts=2" "ExecMainStartTimestamp=@1795453365" "ActiveState=active" "Result=success" "ExecMainStatus=0" "MemoryCurrent=5688541184" "MemoryPeak=16464990208"' \
  > "${stub_bin}/systemctl"
chmod +x "${stub_bin}/systemctl"

# Note: hub-textfile-metrics.sh uses `declare -A` (bash 4+ on Linux); run it
# with bash if >=4 or skip the associative-array execution on macOS bash 3.2
# after checking shell syntax and the memory property/metric contract.
if ((BASH_VERSINFO[0] >= 4)); then
  PATH="${stub_bin}:${PATH}" NL_TEXTFILE_DIR="$out_dir" bash "$textfile_script"
  prom="${out_dir}/nativelink_hub.prom"
  grep -q -x 'nativelink_hub_restarts_total 2' "$prom"
  grep -q -x 'nativelink_hub_start_time_seconds 1795453365' "$prom"
  grep -q -x 'nativelink_hub_up 1' "$prom"
  grep -q -x 'nativelink_hub_last_result{result="success"} 1' "$prom"
  grep -q -x 'nativelink_hub_main_exit_status 0' "$prom"
  grep -q -x 'nativelink_hub_memory_current_bytes 5688541184' "$prom"
  grep -q -x 'nativelink_hub_memory_peak_bytes 16464990208' "$prom"

  printf '%s\n' \
    '#!/bin/bash' \
    'printf "%s\n" "NRestarts=0" "ExecMainStartTimestamp=@1795453365" "ActiveState=active" "Result=success" "ExecMainStatus=0" "MemoryCurrent=[not set]" "MemoryPeak=infinity"' \
    > "${stub_bin}/systemctl"
  PATH="${stub_bin}:${PATH}" NL_TEXTFILE_DIR="$out_dir" bash "$textfile_script"
  if grep -q 'nativelink_hub_memory_' "$prom"; then
    echo "FAIL: non-numeric memory values must not be emitted" >&2
    cat "$prom" >&2
    exit 1
  fi
else
  bash -n "$textfile_script"
  for name in MemoryCurrent MemoryPeak nativelink_hub_memory_current_bytes nativelink_hub_memory_peak_bytes; do
    grep -q -F "$name" "$textfile_script"
  done
  echo "bash 3.2: memory exporter syntax and names checked; runtime requires bash 4+"
fi

echo "ok"
