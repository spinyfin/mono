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

path = sys.argv[1]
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
    "nativelink_hub_journal_watch_up 0",
):
    assert metric in jtext, f"missing {metric!r} in:\n{jtext}"

# --- Reconnect resumes the cursor and counts gap events exactly once ---
from unittest.mock import patch
from types import SimpleNamespace
import io

# The compressed CAS has physical sizes unrelated to its digest filenames.
# Logical traffic must not inflate the disk-usage snapshot between scans.
assert [p.rsplit("/", 2)[1] for p in mod._CONTENTS] == ["cas-zstd-small-content-v1", "cas-zstd-large-content-v1"]
assert [p.rsplit("/", 2)[1] for p in mod._TMPS] == ["cas-zstd-small-tmp-v1", "cas-zstd-large-tmp-v1"]
with patch.dict(mod._st, {"ins_n": 5, "ev_n": 2, "ins_b": 9000, "ev_b": 3000,
                          "scan": (100, 10, 1234, 50, 1, 1, (0, 0))}):
    lines = mod.eviction()
    assert "nativelink_hub_cas_entries 13" in lines
    assert "nativelink_hub_cas_content_bytes 1234" in lines
    assert "nativelink_hub_cas_inserted_bytes_total 9000" in lines
    assert "nativelink_hub_cas_evicted_bytes_total 3000" in lines

# Scan both physical namespaces, and sum configured caps from the live process.
import tempfile
from pathlib import Path
with tempfile.TemporaryDirectory() as tmp:
    contents = (str(Path(tmp) / "small"), str(Path(tmp) / "large"))
    for directory, payload in zip(contents, (b"abc", b"defgh")):
        Path(directory).mkdir()
        (Path(directory) / "blob").write_bytes(payload)
    with patch.object(mod, "_CONTENTS", contents), patch.object(mod.os, "setpriority"), \
         patch.object(mod.ctypes, "CDLL"), patch.object(mod.time, "sleep", side_effect=InterruptedError):
        try:
            mod._scan_loop()
        except InterruptedError:
            pass
    assert mod._st["scan"][1:3] == (2, 8), mod._st["scan"]
    assert mod._partitions["small"]["scan"][1:3] == (1, 3)
    assert mod._partitions["large"]["scan"][1:3] == (1, 5)

# Derive the small cap from the hub template, then check both cap sources.
config = Path(path).with_name("hub.json5").read_text()
config = re.sub(r"//[^\n]*", "", config)
config = re.sub(r"([\{,]\s*)([a-zA-Z_][a-zA-Z_0-9]*)(\s*:)", lambda m: m[1] + chr(34) + m[2] + chr(34) + m[3], config)
config = json.loads(re.sub(r",\s*([}\]])", r"\1", config))
cas = next(s for s in config["stores"] if s["name"] == "CAS_MAIN_STORE")
small_cap = int(cas["size_partitioning"]["lower_store"]["compression"]["backend"]["filesystem"]["eviction_policy"]["max_bytes"])
with patch.object(mod.subprocess, "run", side_effect=OSError), patch.dict(os.environ, {"NL_HUB_CAS_LARGE_MAX_BYTES": "123"}):
    assert mod.hub_cas_cap() == small_cap + 123
with patch.object(mod.subprocess, "run", return_value=SimpleNamespace(stdout="123")), patch("builtins.open", return_value=io.BytesIO(b"NL_HUB_CAS_LARGE_MAX_BYTES=456\0")):
    assert mod.hub_cas_cap() == small_cap + 456

# Independent retention frontiers and physical sizes remain observable.
for partition, age, size in (("small", 800, 3), ("large", 20, 5)):
    mod._partitions[partition].update(ins_n=4, ev_n=1, ins_b=100, ev_b=10,
        scan=(100, 10, size, 50, 1, 1, (0, 0)))
    mod._partition_recent[partition].append((1000, 1000-age, 100))
with patch.object(mod.time, "time", return_value=1000):
    lines = mod.eviction()
for partition, age, size in (("small", 800, 3), ("large", 20, 5)):
    for metric, value in (("oldest_entry_age_seconds", age), ("content_bytes", size),
                          ("entries", 13), ("inserted_entries_total", 4),
                          ("evicted_entries_total", 1), ("inserted_bytes_total", 100),
                          ("evicted_bytes_total", 10)):
        assert f"nativelink_hub_cas_{metric}{{partition=\"{partition}\"}} {value}" in lines, lines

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
    fake_bin.write_text("#!/bin/sh\necho nativelink 1.8.6+zstd-at-rest.size-partitioning\n")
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
        "binary_version": "1.8.6+zstd-at-rest.size-partitioning",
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
        "binary_version": "1.8.6+zstd-at-rest.size-partitioning",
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
        "nativelink_hub_version_info{binary_version=\"1.8.6+zstd-at-rest.size-partitioning\",release_version=\"36603-" + "a" * 40 + "\"} 1",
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
        "binary_version": "1.8.6+zstd-at-rest.size-partitioning",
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
    assert ver_ok == "1.8.6+zstd-at-rest.size-partitioning" and sha_ok == bin_sha, (ver_ok, sha_ok)
    assert mod._version_cache["key"] is not None

    # When running binary SHA differs from hub-release-state.json, report unmanaged (build 0).
    fake_bin.write_text("#!/bin/sh\necho nativelink 1.8.6+compressed-restart\n")
    mod._version_cache["key"] = None
    with patch.object(mod, "HUB_HOME", str(vroot)), \
         patch.object(mod, "_hub_process_identity", return_value=(0, "")):
        utext = "\n".join(mod.version_metrics())
    for expected in (
        "nativelink_hub_version_info{binary_version=\"1.8.6+compressed-restart\",release_version=\"unmanaged\"} 1",
        "nativelink_hub_running_release_build_number 0",
        "nativelink_hub_version_behind_approved 1",
        "nativelink_hub_version_behind_approved_since_timestamp_seconds 1797000000",
        "nativelink_hub_version_behind_built 1",
        "nativelink_hub_version_behind_built_since_timestamp_seconds 1797000000",
    ):
        assert expected in utext, f"missing {expected!r} in:\n{utext}"

print("worker-slots-exporter unit tests ok")
' "$slots_exporter"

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
