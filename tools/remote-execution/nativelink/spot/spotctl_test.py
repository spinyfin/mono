"""Unit tests for spotctl.py against a fake admin API, fake az, and fake ssh."""

from __future__ import annotations

import http.server
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import threading
import unittest

import spotctl

SPOT_DIR = Path(__file__).resolve().parent
SPOTCTL = SPOT_DIR / "spotctl.py"


def _write_fake_cmd(directory: Path, name: str, body: str) -> None:
    """Write an executable shell-wrapped Python fake (avoids 255-byte shebang limits)."""
    program = directory / f"{name}.fake.py"
    program.write_text(f"import json, os, sys\n{body}\n", encoding="utf-8")
    launcher = directory / name
    launcher.write_text(
        f'#!/bin/sh\nexec {shlex.quote(sys.executable)} -IS {shlex.quote(str(program))} "$@"\n',
        encoding="utf-8",
    )
    launcher.chmod(0o755)


class SpotCtlTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmpdir.cleanup)
        self.root = Path(self._tmpdir.name)
        self.bin_dir = self.root / "bin"
        self.bin_dir.mkdir()
        self.home = self.root / "home"
        self.hub_dir = self.home / "nativelink-macos-hub"
        self.hub_dir.mkdir(parents=True)
        self.state_dir = self.root / "state"
        self.state_dir.mkdir(parents=True)
        self.off_marker = self.state_dir / "off"
        self.az_dir = self.root / "az"
        self.az_dir.mkdir(mode=0o700)
        os.chmod(self.az_dir, 0o700)
        self.creds_file = self.root / "azure-sp.json"
        self.creds_file.write_text(json.dumps({
            "clientId": "fake-client",
            "clientSecret": "fake-secret",
            "tenantId": "fake-tenant",
        }))
        os.chmod(self.creds_file, 0o600)

        self.repo_dir = self.root / "mono-re"
        producer = self.repo_dir / "tools/remote-execution/nativelink/spot_routing_attestation.py"
        producer.parent.mkdir(parents=True)
        producer.write_text(r"""#!/usr/bin/env python3
import os, sys
from pathlib import Path
sys.stdout.write(Path(os.environ["FAKE_ATTESTATION_FILE"]).read_text())
""", encoding="utf-8")
        producer.chmod(0o755)

        self.fake_state_file = self.root / "fake_state.json"
        self.az_log = self.root / "az.jsonl"
        self.ssh_log = self.root / "ssh.jsonl"
        self.att_file = self.root / "attestation.json"
        self.vm_info = {
            "host": "horza",
            "worker_active": True,
            "worker_version": "nativelink 1.8.6+spinyfin.aaaaaaaaaaaa",
            "worker_binary_sha256": "1" * 64,
            "worker_config_sha256": "2" * 64,
            "machine_id": "mid-horza-1",
            "root_fs_uuid": "uuid-root-1",
            "vm_id": "vm-id-1",
            "os_disk_id": "os-disk-1",
            "image_id": "Canonical:ubuntu:26_04:2026.12.01",
        }
        self.attestation = {
            "schema": "nativelink-spot-routing/v1",
            "mono_commit": "a" * 40,
            "producer_sha256": "3" * 64,
            "host": "horza",
            "scheduler": "MAIN_SCHEDULER",
            "worker_api_uri": "grpc://rbe.dubh.org:50061",
            "worker_config_sha256": "2" * 64,
            "hub_config_sha256": "4" * 64,
            "hub_version": "nativelink 1.8.6+spinyfin.aaaaaaaaaaaa",
            "property_types": {
                "OSFamily": "exact",
                "local_only": "exact",
                "worker_tier": "exact",
                "worker-host": "exact",
            },
            "spot_spillover": {
                "enabled": False,
                "spot_hosts": ["horza", "balveda"],
                "quarantined_hosts": [],
                "quarantine_on_connect": True,
            },
            "static_workers": [
                {"worker-host": "headcrash", "worker_tier": "local", "local_only": "1"},
            ],
        }
        self._write_attestation()

        self.fake_state = {
            "power_state": "VM deallocated",
            "az_start_error": "",
            "az_deallocate_result_state": "VM deallocated",
            "probe_exit": 0,
            "probe_output": "SPOT_PROBE_OK 3 tests executed remotely\n",
            "refuse_pre_exit": 0,
            "refuse_pre_output": "SPOT_COMPILE_REFUSED_OK horza\n",
            "refuse_post_exit": 0,
            "refuse_post_output": "SPOT_COMPILE_REFUSED_OK horza\n",
            "refuse_count": 0,
            "off_on_event": "",
            "ssh_true_exit": 0,
            "az_logged_in": True,
            "vm_info": self.vm_info,
            "stored_attestation": self.att_file.read_text(),
        }
        self._save_fake_state()

        self.hub_state = {
            "workers": [
                {
                    "id": "horza-1",
                    "is_quarantined": True,
                    "is_draining": False,
                    "running_actions": 0,
                    "platform_properties": {
                        "worker-host": "horza",
                        "worker_tier": "spot",
                        "OSFamily": "linux",
                    },
                }
            ],
            "posts": [],
            "running_sequence": [],
            "workers_get_sequence": [],
            "workers_get_status": 200,
            "workers_get_raw": None,
            "worker_id_on_release_check": None,
            "off_on_post": {},
        }
        test = self

        class Hub(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args: object) -> None:
                pass

            def _reply(self, body: bytes, status: int = 200) -> None:
                self.send_response(status)
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self) -> None:
                get_seq = test.hub_state["workers_get_sequence"]
                if get_seq:
                    nxt = get_seq.pop(0)
                    if isinstance(nxt, tuple):
                        status, body = nxt
                        self._reply(body if isinstance(body, bytes) else body.encode(), status=status)
                        return
                    test.hub_state["workers"] = nxt
                    self._reply(json.dumps(nxt).encode())
                    return
                raw = test.hub_state["workers_get_raw"]
                if raw is not None:
                    self._reply(raw if isinstance(raw, bytes) else raw.encode(), status=test.hub_state["workers_get_status"])
                    return
                if test.hub_state["workers_get_status"] != 200:
                    self._reply(b"hub error", status=test.hub_state["workers_get_status"])
                    return
                seq = test.hub_state["running_sequence"]
                if seq:
                    val = seq.pop(0)
                    for w in test.hub_state["workers"]:
                        if w["platform_properties"]["worker-host"] == "horza":
                            w["running_actions"] = val
                self._reply(json.dumps(test.hub_state["workers"]).encode())

            def do_POST(self) -> None:
                path = self.path.split("MAIN_SCHEDULER", 1)[1]
                test.hub_state["posts"].append(path)
                if path in test.hub_state["off_on_post"]:
                    test.off_marker.write_text("off\n")
                if path == "/set_spot_quarantine/horza/0":
                    for w in test.hub_state["workers"]:
                        if w["platform_properties"]["worker-host"] == "horza":
                            w.pop("is_quarantined", None)
                            if test.hub_state["worker_id_on_release_check"]:
                                w["id"] = test.hub_state["worker_id_on_release_check"]
                elif path == "/set_spot_quarantine/horza/1":
                    for w in test.hub_state["workers"]:
                        if w["platform_properties"]["worker-host"] == "horza":
                            w["is_quarantined"] = True
                elif path.startswith("/set_drain_worker/"):
                    draining = path.endswith("/1")
                    for w in test.hub_state["workers"]:
                        if w["platform_properties"]["worker-host"] == "horza":
                            w["is_draining"] = draining
                self._reply(b"ok")

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Hub)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        (self.hub_dir / "hub.env").write_text(f"NL_HUB_ADMIN_LISTEN=127.0.0.1:{server.server_port}\n")

        self.config_path = self.root / "config.json"
        self.config_path.write_text(json.dumps({
            "subscription": "Boss",
            "azure_config_dir": str(self.az_dir),
            "azure_credentials_file": str(self.creds_file),
            "state_dir": str(self.state_dir),
            "off_marker": str(self.off_marker),
            "hub_dir": str(self.hub_dir),
            "repo_dir": str(self.repo_dir),
            "ssh_user": "bduff",
            "ssh_timeout_s": 5,
            "ssh_poll_interval_s": 0.01,
            "register_timeout_s": 5,
            "register_poll_interval_s": 0.01,
            "drain_timeout_s": 1,
            "drain_poll_interval_s": 0.01,
            "leave_timeout_s": 0.2,
            "workers_read_timeout_s": 0.2,
            "hosts": [{"name": "horza", "resource_group": "ci-spot-horza", "enabled": True}],
        }))

        _write_fake_cmd(self.bin_dir, "az", r"""
from pathlib import Path
state_path = Path(os.environ["FAKE_STATE_FILE"])
state = json.loads(state_path.read_text())
log_path = Path(os.environ["FAKE_AZ_LOG"])
with log_path.open("a") as f:
    f.write(json.dumps({"argv": sys.argv[1:], "AZURE_CONFIG_DIR": os.environ.get("AZURE_CONFIG_DIR")}) + "\n")
args = sys.argv[1:]
if args[:2] == ["account", "show"]:
    sys.exit(0 if state.get("az_logged_in", True) else 1)
if args[:2] == ["login", "--service-principal"]:
    state["az_logged_in"] = True
    state_path.write_text(json.dumps(state))
    sys.exit(0)
if args[:2] == ["vm", "get-instance-view"]:
    print(state["power_state"])
    sys.exit(0)
if args[:2] == ["vm", "start"]:
    if state.get("az_start_error"):
        print(state["az_start_error"], file=sys.stderr)
        sys.exit(1)
    state["power_state"] = "VM running"
    state_path.write_text(json.dumps(state))
    sys.exit(0)
if args[:2] == ["vm", "deallocate"]:
    state["power_state"] = state.get("az_deallocate_result_state", "VM deallocated")
    state_path.write_text(json.dumps(state))
    sys.exit(0)
sys.exit(2)
""")

        _write_fake_cmd(self.bin_dir, "ssh", r"""
import urllib.request
from pathlib import Path
state_path = Path(os.environ["FAKE_STATE_FILE"])
state = json.loads(state_path.read_text())
log_path = Path(os.environ["FAKE_SSH_LOG"])
cmd = sys.argv[-1]
stdin_data = sys.stdin.read() if not sys.stdin.isatty() else ""
with log_path.open("a") as f:
    f.write(json.dumps({"argv": sys.argv[1:], "cmd": cmd}) + "\n")
if cmd == "true":
    sys.exit(int(state.get("ssh_true_exit", 0)))
if "NL_CHECK_HOST=" in cmd and "python3 -" in cmd:
    print(json.dumps(state["vm_info"]))
    sys.exit(0)
if cmd == "cat ~/nativelink/worker.json5":
    print("workers: []")
    sys.exit(0)
if "cat ~/nativelink/test-only-routing.json" in cmd:
    if state.get("off_on_event") == "before_spillover":
        Path(os.environ["FAKE_OFF_MARKER"]).write_text("off\n")
    sys.stdout.write(state.get("stored_attestation", ""))
    sys.exit(0)
if "test-only-routing.json.tmp" in cmd:
    state["stored_attestation"] = stdin_data
    state_path.write_text(json.dumps(state))
    sys.exit(0)
if "systemctl --user restart nativelink-worker.service" in cmd:
    sys.exit(0)
if "systemctl --user stop nativelink-worker.service" in cmd:
    if os.environ.get("FAKE_STOP_SIGNAL"):
        Path(os.environ["FAKE_STOP_SIGNAL"]).write_text("stopped\n")
    sys.exit(0)
if "spot-probe.sh probe" in cmd:
    sys.stdout.write(state.get("probe_output", ""))
    if state.get("off_on_event") == "after_probe":
        Path(os.environ["FAKE_OFF_MARKER"]).write_text("off\n")
    sys.exit(int(state.get("probe_exit", 0)))
if "spot-probe.sh refuse-compile" in cmd:
    count = int(state.get("refuse_count", 0))
    state["refuse_count"] = count + 1
    state_path.write_text(json.dumps(state))
    if count == 0:
        sys.stdout.write(state.get("refuse_pre_output", ""))
        if state.get("off_on_event") == "after_refuse_pre":
            Path(os.environ["FAKE_OFF_MARKER"]).write_text("off\n")
        sys.exit(int(state.get("refuse_pre_exit", 0)))
    sys.stdout.write(state.get("refuse_post_output", ""))
    if state.get("off_on_event") == "after_refuse_post":
        Path(os.environ["FAKE_OFF_MARKER"]).write_text("off\n")
    sys.exit(int(state.get("refuse_post_exit", 0)))
sys.exit(2)
""")

    def _write_attestation(self) -> None:
        self.att_file.write_text(json.dumps(self.attestation, indent=2) + "\n")

    def _save_fake_state(self) -> None:
        self.fake_state_file.write_text(json.dumps(self.fake_state))

    def _load_fake_state(self) -> dict[str, object]:
        return json.loads(self.fake_state_file.read_text())

    def _run(self, *args: str, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
        env = {
            **os.environ,
            "HOME": str(self.home),
            "PATH": str(self.bin_dir) + os.pathsep + os.environ["PATH"],
            "FAKE_STATE_FILE": str(self.fake_state_file),
            "FAKE_AZ_LOG": str(self.az_log),
            "FAKE_SSH_LOG": str(self.ssh_log),
            "FAKE_ATTESTATION_FILE": str(self.att_file),
            "FAKE_OFF_MARKER": str(self.off_marker),
        }
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [sys.executable, str(SPOTCTL), "--config", str(self.config_path), *args],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def _read_az_calls(self) -> list[dict[str, object]]:
        if not self.az_log.exists():
            return []
        return [json.loads(line) for line in self.az_log.read_text().splitlines() if line.strip()]

    def _read_ssh_cmds(self) -> list[str]:
        if not self.ssh_log.exists():
            return []
        return [json.loads(line)["cmd"] for line in self.ssh_log.read_text().splitlines() if line.strip()]

    def _qual_file(self) -> Path:
        return self.state_dir / "qualifications" / "horza.json"

    def _seed_matching_qualification(self) -> dict[str, object]:
        identities = spotctl.build_identities("horza", self.vm_info, self.attestation)
        record = {
            "schema": spotctl.QUALIFICATION_SCHEMA,
            "host": "horza",
            "passed": True,
            "qualified_at": "2026-12-26T00:00:00Z",
            "worker_id": "horza-1",
            "identities": identities,
        }
        self._qual_file().parent.mkdir(parents=True, exist_ok=True)
        self._qual_file().write_text(json.dumps(record, indent=2) + "\n")
        return record

    def _prepare_pause_removes_worker(self) -> None:
        stop_signal = self.root / "stopped"
        stop_signal.unlink(missing_ok=True)
        # Clear worker list as soon as stop completes via a short background watcher.
        def watch() -> None:
            import time
            while not stop_signal.exists():
                time.sleep(0.01)
            self.hub_state["workers"] = []
        threading.Thread(target=watch, daemon=True).start()
        self.stop_signal = stop_signal

    def _run_with_stop_signal(self, *args: str) -> subprocess.CompletedProcess[str]:
        self._prepare_pause_removes_worker()
        return self._run(*args, extra_env={"FAKE_STOP_SIGNAL": str(self.stop_signal)})

    def test_start_with_matching_qualification_skips_probe_and_prints_stage_timings(self) -> None:
        self._seed_matching_qualification()
        res = self._run("start", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OK, res.stdout + res.stderr)
        self.assertIn("SPOT_FAST_CLEARED horza horza-1", res.stdout)
        self.assertIn("RELEASED_AFTER_REGISTER ", res.stdout)
        for stage in ("vm_start", "ssh_wait", "identity_check", "attestation", "wait_registered", "enable_spillover", "release_quarantine"):
            self.assertIn(f"STAGE {stage} ", res.stdout)
        self.assertIn("TOTAL ", res.stdout)
        # Never invokes spot-probe.sh!
        self.assertFalse(any("spot-probe.sh" in c for c in self._read_ssh_cmds()))
        self.assertEqual(self.hub_state["posts"], ["/set_spot_spillover/1", "/set_spot_quarantine/horza/0"])
        # Every az call uses private AZURE_CONFIG_DIR and never calls `vm show --show-details`.
        az_calls = self._read_az_calls()
        self.assertTrue(az_calls)
        for call in az_calls:
            self.assertEqual(call["AZURE_CONFIG_DIR"], str(self.az_dir))
            self.assertNotEqual(call["argv"][:2], ["vm", "show"])
            self.assertNotIn("--show-details", call["argv"])

    def test_clear_only_with_matching_qualification_does_not_call_az_start(self) -> None:
        self.fake_state["power_state"] = "VM running"
        self._save_fake_state()
        self._seed_matching_qualification()
        res = self._run("clear", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OK, res.stdout + res.stderr)
        self.assertIn("SPOT_FAST_CLEARED horza horza-1", res.stdout)
        self.assertEqual(self._read_az_calls(), [])
        self.assertFalse(any("spot-probe.sh" in c for c in self._read_ssh_cmds()))

    def test_missing_or_corrupt_qualification_refuses_to_release_and_pauses(self) -> None:
        for label, content in (
            ("missing", None),
            ("corrupt", "{not json"),
            ("wrong_schema", json.dumps({"schema": "wrong", "host": "horza", "passed": True})),
            ("not_passed", json.dumps({"schema": spotctl.QUALIFICATION_SCHEMA, "host": "horza", "passed": False})),
        ):
            with self.subTest(label=label):
                self.hub_state["workers"] = [{
                    "id": "horza-1",
                    "is_quarantined": True,
                    "is_draining": False,
                    "running_actions": 0,
                    "platform_properties": {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "linux"},
                }]
                self.hub_state["posts"].clear()
                self.fake_state["power_state"] = "VM running"
                self._save_fake_state()
                if content is None:
                    self._qual_file().unlink(missing_ok=True)
                else:
                    self._qual_file().parent.mkdir(parents=True, exist_ok=True)
                    self._qual_file().write_text(content)
                res = self._run_with_stop_signal("clear", "horza")
                self.assertEqual(res.returncode, spotctl.EXIT_NEEDS_QUALIFICATION, res.stdout + res.stderr)
                self.assertIn("NEEDS_QUALIFICATION horza", res.stderr)
                self.assertIn("spotctl qualify horza", res.stderr)
                self.assertNotIn("/set_spot_spillover/1", self.hub_state["posts"])
                self.assertNotIn("/set_spot_quarantine/horza/0", self.hub_state["posts"])
                self.assertIn("/set_spot_quarantine/horza/1", self.hub_state["posts"])
                self.assertEqual(self._load_fake_state()["power_state"], "VM deallocated")

    def test_each_changed_identity_forces_qualification(self) -> None:
        mutations = [
            ("worker_version", lambda: self.vm_info.__setitem__("worker_version", "nativelink 1.8.7+spinyfin.bbbbbbbbbbbb")),
            ("worker_binary_sha256", lambda: self.vm_info.__setitem__("worker_binary_sha256", "9" * 64)),
            ("worker_config_sha256", lambda: (
                self.vm_info.__setitem__("worker_config_sha256", "8" * 64),
                self.attestation.__setitem__("worker_config_sha256", "8" * 64),
                self._write_attestation(),
            )),
            ("hub_version", lambda: (
                self.attestation.__setitem__("hub_version", "nativelink 1.8.7+spinyfin.cccccccccccc"),
                self._write_attestation(),
            )),
            ("hub_config_sha256", lambda: (
                self.attestation.__setitem__("hub_config_sha256", "7" * 64),
                self._write_attestation(),
            )),
            ("producer_sha256", lambda: (
                self.attestation.__setitem__("producer_sha256", "6" * 64),
                self._write_attestation(),
            )),
            ("property_types", lambda: (
                self.attestation.__setitem__("property_types", {
                    **self.attestation["property_types"],
                    "worker_tier": "regex",
                }),
                self._write_attestation(),
            )),
            ("spot_hosts", lambda: (
                self.attestation["spot_spillover"].__setitem__("spot_hosts", ["horza"]),
                self._write_attestation(),
            )),
            ("quarantine_on_connect", lambda: (
                self.attestation["spot_spillover"].__setitem__("quarantine_on_connect", False),
                self._write_attestation(),
            )),
            ("worker_api_uri", lambda: (
                self.attestation.__setitem__("worker_api_uri", "grpc://rbe-alt.dubh.org:50061"),
                self._write_attestation(),
            )),
            ("machine_id", lambda: self.vm_info.__setitem__("machine_id", "mid-new")),
            ("root_fs_uuid", lambda: self.vm_info.__setitem__("root_fs_uuid", "uuid-new")),
            ("vm_id", lambda: self.vm_info.__setitem__("vm_id", "vm-id-new")),
            ("os_disk_id", lambda: self.vm_info.__setitem__("os_disk_id", "os-disk-new")),
            ("image_id", lambda: self.vm_info.__setitem__("image_id", "Canonical:ubuntu:26_04:2026.12.99")),
        ]
        for field, mutate in mutations:
            with self.subTest(field=field):
                # Reset baseline
                self.vm_info.update({
                    "worker_version": "nativelink 1.8.6+spinyfin.aaaaaaaaaaaa",
                    "worker_binary_sha256": "1" * 64,
                    "worker_config_sha256": "2" * 64,
                    "machine_id": "mid-horza-1",
                    "root_fs_uuid": "uuid-root-1",
                    "vm_id": "vm-id-1",
                    "os_disk_id": "os-disk-1",
                    "image_id": "Canonical:ubuntu:26_04:2026.12.01",
                })
                self.attestation.update({
                    "worker_config_sha256": "2" * 64,
                    "hub_config_sha256": "4" * 64,
                    "hub_version": "nativelink 1.8.6+spinyfin.aaaaaaaaaaaa",
                    "producer_sha256": "3" * 64,
                    "worker_api_uri": "grpc://rbe.dubh.org:50061",
                    "property_types": {
                        "OSFamily": "exact",
                        "local_only": "exact",
                        "worker_tier": "exact",
                        "worker-host": "exact",
                    },
                    "spot_spillover": {
                        "enabled": False,
                        "spot_hosts": ["horza", "balveda"],
                        "quarantined_hosts": [],
                        "quarantine_on_connect": True,
                    },
                })
                self._write_attestation()
                self._seed_matching_qualification()
                mutate()
                self.fake_state["vm_info"] = dict(self.vm_info)
                self.fake_state["power_state"] = "VM running"
                self._save_fake_state()
                self.hub_state["workers"] = [{
                    "id": "horza-1",
                    "is_quarantined": True,
                    "is_draining": False,
                    "running_actions": 0,
                    "platform_properties": {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "linux"},
                }]
                self.hub_state["posts"].clear()
                res = self._run_with_stop_signal("clear", "horza")
                self.assertEqual(res.returncode, spotctl.EXIT_NEEDS_QUALIFICATION, f"{field}: {res.stdout}{res.stderr}")
                self.assertIn(field, res.stderr)
                self.assertNotIn("/set_spot_quarantine/horza/0", self.hub_state["posts"])

    def test_qualify_happy_path_writes_record_and_enables_fast_start(self) -> None:
        res = self._run("qualify", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OK, res.stdout + res.stderr)
        self.assertIn("SPOT_QUALIFIED horza horza-1", res.stdout)
        record = json.loads(self._qual_file().read_text())
        self.assertEqual(record["schema"], spotctl.QUALIFICATION_SCHEMA)
        self.assertTrue(record["passed"])
        self.assertEqual(record["identities"]["vm_id"], "vm-id-1")
        self.assertEqual(
            self.hub_state["posts"],
            ["/set_spot_spillover/1", "/set_spot_quarantine/horza/0"],
        )
        # Subsequent clear runs fast with zero probes!
        self.ssh_log.unlink(missing_ok=True)
        self.hub_state["workers"][0]["is_quarantined"] = True
        self.hub_state["posts"].clear()
        fast = self._run("clear", "horza")
        self.assertEqual(fast.returncode, spotctl.EXIT_OK, fast.stdout + fast.stderr)
        self.assertFalse(any("spot-probe.sh" in c for c in self._read_ssh_cmds()))

    def test_failed_qualify_leaves_no_passing_record_quarantines_and_pauses(self) -> None:
        for case, overrides in (
            ("probe_failed", {"probe_exit": 1}),
            ("refuse_pre_failed", {"refuse_pre_exit": 1}),
            ("refuse_post_failed", {"refuse_post_exit": 1}),
        ):
            with self.subTest(case=case):
                self._seed_matching_qualification()
                self.hub_state["workers"] = [{
                    "id": "horza-1",
                    "is_quarantined": True,
                    "is_draining": False,
                    "running_actions": 0,
                    "platform_properties": {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "linux"},
                }]
                self.hub_state["posts"].clear()
                self.fake_state.update({
                    "power_state": "VM running",
                    "probe_exit": 0,
                    "refuse_pre_exit": 0,
                    "refuse_post_exit": 0,
                    "refuse_count": 0,
                    **overrides,
                })
                self._save_fake_state()
                res = self._run_with_stop_signal("qualify", "horza")
                self.assertEqual(res.returncode, spotctl.EXIT_ERROR, res.stdout + res.stderr)
                self.assertFalse(self._qual_file().exists(), f"{case} left a passing record behind")
                self.assertIn("/set_spot_quarantine/horza/1", self.hub_state["posts"])
                self.assertEqual(self._load_fake_state()["power_state"], "VM deallocated")

    def test_worker_id_mismatch_refuses_release_and_pauses(self) -> None:
        self._seed_matching_qualification()
        self.fake_state["power_state"] = "VM running"
        self._save_fake_state()
        self.hub_state["worker_id_on_release_check"] = "horza-2"
        res = self._run_with_stop_signal("clear", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_ERROR, res.stdout + res.stderr)
        # spot-admin.py immediately re-quarantines when worker ID changed during release.
        self.assertIn("/set_spot_quarantine/horza/1", self.hub_state["posts"])
        self.assertEqual(self._load_fake_state()["power_state"], "VM deallocated")

    def test_off_marker_checks_during_clear(self) -> None:
        self._seed_matching_qualification()
        # 1. Off at entry
        self.off_marker.write_text("off\n")
        res = self._run("clear", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OFF_SET)
        self.assertEqual(self.hub_state["posts"], [])

        # 2. Off appears mid-clear before spillover is enabled
        self.off_marker.unlink()
        self.hub_state["posts"].clear()
        self.fake_state["off_on_event"] = "before_spillover"
        self.fake_state["power_state"] = "VM running"
        self._save_fake_state()
        res = self._run("clear", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OFF_SET, res.stdout + res.stderr)
        self.assertNotIn("/set_spot_spillover/1", self.hub_state["posts"])
        self.assertNotIn("/set_spot_quarantine/horza/0", self.hub_state["posts"])

        # 3. Off appears before release (right after spillover enable)
        self.off_marker.unlink()
        self.fake_state["off_on_event"] = ""
        self._save_fake_state()
        self.hub_state["off_on_post"] = {"/set_spot_spillover/1": True}
        res = self._run("clear", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OFF_SET, res.stdout + res.stderr)
        self.assertNotIn("/set_spot_quarantine/horza/0", self.hub_state["posts"])
        self.assertIn("/set_spot_spillover/0", self.hub_state["posts"])

        # 4. Off appears immediately after release -> re-quarantined, EXIT_OFF_SET
        self.off_marker.unlink()
        self.hub_state["posts"].clear()
        self.hub_state["off_on_post"] = {"/set_spot_quarantine/horza/0": True}
        res = self._run("clear", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OFF_SET, res.stdout + res.stderr)
        self.assertEqual(self.hub_state["posts"][-1], "/set_spot_quarantine/horza/1")
        self.assertTrue(self.hub_state["workers"][0]["is_quarantined"])

    def test_off_marker_checks_during_qualify(self) -> None:
        # Off appears mid-qualify before spillover is enabled -> no spillover, no release, no record.
        self.fake_state["off_on_event"] = "before_spillover"
        self.fake_state["power_state"] = "VM running"
        self._save_fake_state()
        res = self._run("qualify", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OFF_SET, res.stdout + res.stderr)
        self.assertNotIn("/set_spot_spillover/1", self.hub_state["posts"])
        self.assertNotIn("/set_spot_quarantine/horza/0", self.hub_state["posts"])
        self.assertFalse(self._qual_file().exists())

        # Off appears after pre-release compile refusal (before release) -> no release, no record.
        self.off_marker.unlink()
        self.hub_state["posts"].clear()
        self.fake_state["off_on_event"] = "after_refuse_pre"
        self.fake_state["power_state"] = "VM running"
        self._save_fake_state()
        res = self._run("qualify", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OFF_SET, res.stdout + res.stderr)
        self.assertNotIn("/set_spot_quarantine/horza/0", self.hub_state["posts"])
        self.assertIn("/set_spot_spillover/0", self.hub_state["posts"])
        self.assertFalse(self._qual_file().exists())

        # Off appears after post-release compile refusal -> re-quarantined, no record.
        self.off_marker.unlink()
        self.hub_state["posts"].clear()
        self.fake_state["off_on_event"] = "after_refuse_post"
        self.fake_state["refuse_count"] = 0
        self._save_fake_state()
        res = self._run("qualify", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OFF_SET, res.stdout + res.stderr)
        self.assertEqual(self.hub_state["posts"][-1], "/set_spot_quarantine/horza/1")
        self.assertFalse(self._qual_file().exists())

    def test_qualify_post_release_failure_with_off_marker_requarantines(self) -> None:
        self.fake_state.update({
            "power_state": "VM running",
            "refuse_post_exit": 1,
            "off_on_event": "after_refuse_post",
            "refuse_count": 0,
        })
        self._save_fake_state()
        res = self._run("qualify", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OFF_SET, res.stdout + res.stderr)
        quarantine_posts = [p for p in self.hub_state["posts"] if p.startswith("/set_spot_quarantine/horza/")]
        self.assertEqual(quarantine_posts[-1], "/set_spot_quarantine/horza/1")
        self.assertIn("/set_spot_spillover/0", self.hub_state["posts"])
        self.assertTrue(self.hub_state["workers"][0]["is_quarantined"])
        self.assertFalse(self._qual_file().exists())

    def test_start_pauses_vm_when_ssh_never_comes_up(self) -> None:
        self.fake_state["ssh_true_exit"] = 1
        self.fake_state["power_state"] = "VM deallocated"
        self.fake_state["ssh_timeout_s"] = 0.2
        self._save_fake_state()
        cfg = json.loads(self.config_path.read_text())
        cfg["ssh_timeout_s"] = 0.2
        self.config_path.write_text(json.dumps(cfg))
        res = self._run_with_stop_signal("start", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_ERROR, res.stdout + res.stderr)
        self.assertEqual(self._load_fake_state()["power_state"], "VM deallocated")

    def test_restart_ignores_old_worker_id_and_waits_through_overlap(self) -> None:
        self._seed_matching_qualification()
        self.fake_state["power_state"] = "VM running"
        self.fake_state["stored_attestation"] = ""  # force install + worker restart
        self._save_fake_state()
        old_row = {
            "id": "horza-1",
            "is_quarantined": True,
            "is_draining": False,
            "running_actions": 0,
            "platform_properties": {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "linux"},
        }
        new_row = {
            "id": "horza-2",
            "is_quarantined": True,
            "is_draining": False,
            "running_actions": 0,
            "platform_properties": {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "linux"},
        }
        self.hub_state["workers"] = [dict(old_row)]
        # Initial read + _current_worker_id see old_row, then overlap, then only new_row.
        self.hub_state["workers_get_sequence"] = [
            [dict(old_row)],
            [dict(old_row)],
            [dict(old_row)],
            [dict(old_row), dict(new_row)],
            [dict(new_row)],
        ]
        res = self._run("clear", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OK, res.stdout + res.stderr)
        self.assertIn("SPOT_FAST_CLEARED horza horza-2", res.stdout)

    def test_already_released_worker_is_left_running(self) -> None:
        for command in ("start", "clear", "qualify"):
            with self.subTest(command=command):
                self._seed_matching_qualification()
                self.hub_state["workers"] = [{
                    "id": "horza-1",
                    "is_quarantined": False,
                    "is_draining": False,
                    "running_actions": 0,
                    "platform_properties": {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "linux"},
                }]
                self.hub_state["posts"].clear()
                self.fake_state["power_state"] = "VM running"
                self._save_fake_state()
                self.ssh_log.unlink(missing_ok=True)
                res = self._run(command, "horza")
                if command in ("start", "clear"):
                    self.assertEqual(res.returncode, spotctl.EXIT_OK, res.stdout + res.stderr)
                    self.assertIn("ALREADY_RELEASED horza horza-1", res.stdout)
                else:
                    self.assertEqual(res.returncode, spotctl.EXIT_ERROR, res.stdout + res.stderr)
                    self.assertIn("already registered and released", res.stderr)
                self.assertEqual(self.hub_state["posts"], [])
                self.assertEqual(self._load_fake_state()["power_state"], "VM running")
                self.assertTrue(self._qual_file().exists())
                self.assertFalse(any("systemctl --user stop" in c for c in self._read_ssh_cmds()))

    def test_pause_refuses_to_stop_or_deallocate_when_hub_workers_unreadable(self) -> None:
        for label, status, raw in (
            ("http_500", 500, b"boom"),
            ("invalid_json", 200, b"{not json"),
        ):
            with self.subTest(label=label):
                self.fake_state["power_state"] = "VM running"
                self._save_fake_state()
                self.ssh_log.unlink(missing_ok=True)
                self.hub_state["workers_get_status"] = status
                self.hub_state["workers_get_raw"] = raw
                res = self._run("pause", "horza")
                self.assertEqual(res.returncode, spotctl.EXIT_ERROR, res.stdout + res.stderr)
                self.assertIn("cannot read /workers before pausing horza", res.stderr)
                self.assertFalse(any("systemctl --user stop" in c for c in self._read_ssh_cmds()))
                self.assertEqual(self._load_fake_state()["power_state"], "VM running")

    def test_pause_confirm_removed_fails_when_hub_unreadable(self) -> None:
        self.fake_state["power_state"] = "VM running"
        self._save_fake_state()
        # First read shows no worker; subsequent reads in confirm_removed fail with 500.
        self.hub_state["workers"] = []
        self.hub_state["workers_get_sequence"] = [[]]
        self.hub_state["workers_get_status"] = 500
        self.hub_state["workers_get_raw"] = b"boom"
        res = self._run("pause", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_ERROR, res.stdout + res.stderr)
        self.assertIn("cannot read /workers while confirming horza stopped", res.stderr)
        self.assertEqual(self._load_fake_state()["power_state"], "VM running")

    def test_azure_login_uses_secret_file_not_cmdline(self) -> None:
        self.fake_state["az_logged_in"] = False
        self._save_fake_state()
        res = self._run("status", "--json")
        self.assertEqual(res.returncode, spotctl.EXIT_OK, res.stdout + res.stderr)
        login_calls = [c["argv"] for c in self._read_az_calls() if c["argv"][:2] == ["login", "--service-principal"]]
        self.assertEqual(len(login_calls), 1)
        p_idx = login_calls[0].index("-p")
        p_arg = login_calls[0][p_idx + 1]
        self.assertTrue(p_arg.startswith("@"), p_arg)
        self.assertNotIn("fake-secret", login_calls[0])
        self.assertFalse(Path(p_arg[1:]).exists())

    def test_ssh_sets_keepalive_and_converts_timeout_to_spot_error(self) -> None:
        cfg = json.loads(self.config_path.read_text())
        seen_cmds: list[list[str]] = []

        def fake_run(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            seen_cmds.append(cmd)
            raise subprocess.TimeoutExpired(cmd, timeout=5)

        orig = spotctl.subprocess.run
        spotctl.subprocess.run = fake_run  # type: ignore[assignment]
        try:
            with self.assertRaises(spotctl.SpotError) as ctx:
                spotctl._run_ssh(cfg, "horza", "echo hi", timeout_s=5)
        finally:
            spotctl.subprocess.run = orig  # type: ignore[assignment]
        self.assertIn("timed out", str(ctx.exception))
        self.assertIn("ServerAliveInterval=15", seen_cmds[0])
        self.assertIn("ServerAliveCountMax=4", seen_cmds[0])

    def test_missing_imds_image_reference_yields_empty_string(self) -> None:
        # Exercise the image_id expression directly from _REMOTE_CHECK_AND_IDENTITY_PY.
        snippet = "\n".join(
            line for line in spotctl._REMOTE_CHECK_AND_IDENTITY_PY.splitlines()
            if "img = sp.get" in line
            or line.startswith("if img.get")
            or line.startswith("    image_id")
            or line.startswith("else:")
            or line.startswith("    parts =")
            or line.startswith("    if not parts[3]:")
            or line.startswith("        parts[3] =")
        )
        ns: dict[str, object] = {"sp": {}}
        exec(snippet, ns)
        self.assertEqual(ns["image_id"], "")

    def test_azure_no_capacity_returns_distinct_exit_code(self) -> None:
        self.fake_state["az_start_error"] = "ERROR: (AllocationFailed) Allocation failed due to insufficient capacity"
        self._save_fake_state()
        res = self._run("start", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_NO_CAPACITY, res.stdout + res.stderr)
        self.assertEqual(self.hub_state["posts"], [])

    def test_pause_waits_for_two_consecutive_zero_reads_and_never_stops_while_busy(self) -> None:
        self.fake_state["power_state"] = "VM running"
        self._save_fake_state()
        # sequence: initial list, poll 1 (2 busy), poll 2 (0), poll 3 (1 busy -> resets), poll 4 (0), poll 5 (0 -> drained!)
        self.hub_state["running_sequence"] = [2, 2, 0, 1, 0, 0]
        res = self._run_with_stop_signal("pause", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_OK, res.stdout + res.stderr)
        self.assertIn("DRAINED_OK horza-1", res.stdout)
        self.assertIn("SPOT_PAUSED horza", res.stdout)
        self.assertEqual(self._load_fake_state()["power_state"], "VM deallocated")

    def test_pause_times_out_without_stopping_worker_when_busy(self) -> None:
        self.fake_state["power_state"] = "VM running"
        self._save_fake_state()
        self.hub_state["workers"][0]["running_actions"] = 3
        res = self._run("pause", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_ERROR, res.stdout + res.stderr)
        self.assertFalse(any("systemctl --user stop" in c for c in self._read_ssh_cmds()))
        self.assertEqual(self._load_fake_state()["power_state"], "VM running")

    def test_pause_rejects_vm_stopped_not_deallocated(self) -> None:
        self.fake_state["power_state"] = "VM running"
        self.fake_state["az_deallocate_result_state"] = "VM stopped"
        self._save_fake_state()
        res = self._run_with_stop_signal("pause", "horza")
        self.assertEqual(res.returncode, spotctl.EXIT_ERROR, res.stdout + res.stderr)
        self.assertIn("VM stopped", res.stderr)

    def test_status_reports_azure_power_hub_and_qualification(self) -> None:
        self._seed_matching_qualification()
        self.fake_state["power_state"] = "VM deallocated"
        self._save_fake_state()
        res = self._run("status", "--json")
        self.assertEqual(res.returncode, spotctl.EXIT_OK, res.stdout + res.stderr)
        data = json.loads(res.stdout)
        self.assertFalse(data["off"])
        self.assertEqual(data["hosts"][0]["azure_power_state"], "VM deallocated")
        self.assertEqual(data["hosts"][0]["qualification"]["status"], "qualified")
        self.assertTrue(data["hosts"][0]["hub"]["registered"])
        self.assertTrue(data["hosts"][0]["hub"]["is_quarantined"])

    def test_insecure_credentials_mode_is_refused(self) -> None:
        os.chmod(self.creds_file, 0o644)
        res = self._run("status")
        self.assertIn("insecure mode", res.stdout)


if __name__ == "__main__":
    unittest.main()
