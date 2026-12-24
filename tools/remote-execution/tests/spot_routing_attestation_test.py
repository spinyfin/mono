#!/usr/bin/env python3
"""Tests for spot_routing_attestation.py against an isolated hub and synthetic workers."""

from __future__ import annotations

import hashlib
import http.server
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest

REPO_ROOT = Path(__file__).resolve().parents[3]
PRODUCER_PATH = REPO_ROOT / "tools/remote-execution/nativelink/spot_routing_attestation.py"
HUB_JSON5 = """
{
  data: "${NL_HUB_DATA}",
  schedulers: [{
    name: "MAIN_SCHEDULER",
    simple: {
      supported_platform_properties: {
        OSFamily: "exact", local_only: "exact",
        worker_tier: "exact", "worker-host": "exact",
      },
      spot_spillover: {
        enabled: false,
        spot_hosts: ["horza", "balveda"],
        quarantine_on_connect: true,
      },
    },
  }],
}
"""


_SPEC = importlib.util.spec_from_file_location("spot_routing_attestation", PRODUCER_PATH)
assert _SPEC is not None and _SPEC.loader is not None
sra = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(sra)

VALID_COMMIT = "a" * 40
VALID_VERSION = "nativelink 1.8.6+spinyfin.c19612069f4c"


def _worker_json5(
    *,
    host: str = "horza",
    name: str | None = None,
    entrypoint: str = "/home/bduff/nativelink/action-sandbox.sh",
    uri: str = "grpc://rbe.dubh.org:50061",
    tier: list[str] = ["spot"],
    os_family: list[str] = ["linux"],
    worker_host: list[str] | None = None,
    local_only: list[str] | None = None,
) -> str:
    extra = f'          local_only: {{ values: {json.dumps(local_only)} }},\n' if local_only is not None else ""
    w_name = f"{host}-" if name is None else name
    w_host = [host] if worker_host is None else worker_host
    return f"""// synthetic Spot worker config
{{
  workers: [
    {{
      local: {{
        name: {json.dumps(w_name)},
        worker_api_endpoint: {{ uri: {json.dumps(uri)} }},
        entrypoint: {json.dumps(entrypoint)},
        platform_properties: {{
          cpu_count: {{ values: ["16"] }},
          OSFamily: {{ values: {json.dumps(os_family)} }},
          "worker-host": {{ values: {json.dumps(w_host)} }},
          worker_tier: {{ values: {json.dumps(tier)} }},
{extra}        }},
      }},
    }},
  ],
}}
"""


def _hub_env_text(admin_listen: str) -> str:
    return (
        "# Hub environment\n"
        "NL_HUB_DATA=/mnt/cache/nativelink\n"
        "NL_HUB_CAS_LARGE_MAX_BYTES=3400000000000\n"
        "NL_HUB_CLIENT_LISTEN=0.0.0.0:50051\n"
        "NL_HUB_WORKER_LISTEN=0.0.0.0:50061\n"
        f"NL_HUB_ADMIN_LISTEN={admin_listen}\n"
        "NL_HEALTH_EXPECTED_WORKERS=1\n"
    )


class _IsolatedHub:
    """Loopback HTTP server exposing only /admin/scheduler/MAIN_SCHEDULER/workers."""

    def __init__(self, workers: list[dict[str, object]], status: int = 200, raw_body: bytes | None = None):
        self.workers = workers
        self.status = status
        self.raw_body = raw_body
        self.requests: list[tuple[str, str]] = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args: object) -> None:
                pass

            def do_GET(self) -> None:
                outer.requests.append(("GET", self.path))
                if self.path != "/admin/scheduler/MAIN_SCHEDULER/workers":
                    self.send_response(404)
                    self.end_headers()
                    return
                body = (
                    outer.raw_body
                    if outer.raw_body is not None
                    else json.dumps(outer.workers).encode("utf-8")
                )
                self.send_response(outer.status)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self) -> None:
                outer.requests.append(("POST", self.path))
                self.send_response(405)
                self.end_headers()

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def addr(self) -> str:
        return f"127.0.0.1:{self.server.server_port}"

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class SpotRoutingAttestationTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmpdir = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmpdir.name)
        self.addCleanup(self._tmpdir.cleanup)

        self.worker_cfg = self.tmp / "worker.json5"
        self.worker_cfg.write_text(_worker_json5(), encoding="utf-8")

        self.hub_cfg = self.tmp / "hub.json5"
        self.hub_cfg.write_bytes(HUB_JSON5.encode("utf-8"))

        self.hub_binary = self.tmp / "nativelink"
        self._write_fake_binary(self.hub_binary, VALID_VERSION)

        self.static_worker = {
            "id": "headcrash-11111111-1111-1111-1111-111111111111",
            "is_quarantined": False,
            "platform_properties": {
                "worker-host": "headcrash",
                "worker_tier": "local",
                "local_only": "1",
                "OSFamily": "linux",
            },
        }
        self.hub = _IsolatedHub([self.static_worker])
        self.hub.start()
        self.addCleanup(self.hub.stop)

        self.hub_env_path = self.tmp / "hub.env"
        self.hub_env_path.write_text(_hub_env_text(self.hub.addr), encoding="utf-8")

        self.proc_root = self.tmp / "proc"
        self.pid = 4242
        self._setup_fake_proc(
            pid=self.pid,
            exe_bytes=self.hub_binary.read_bytes(),
            cmdline=[str(self.hub_binary), str(self.hub_cfg.resolve())],
            env={
                **sra.parse_hub_env(self.hub_env_path.read_text(encoding="utf-8")),
                "NL_LOG": "json",
                "PATH": "/usr/bin:/bin",
            },
            start_epoch_s=int(time.time()) + 5,
        )

    def _write_fake_binary(self, path: Path, stdout: str, exit_code: int = 0) -> None:
        path.write_text(
            f"#!/bin/sh\necho {stdout!r}\nexit {exit_code}\n",
            encoding="utf-8",
        )
        path.chmod(0o755)

    def _setup_fake_proc(
        self,
        *,
        pid: int,
        exe_bytes: bytes,
        cmdline: list[str],
        env: dict[str, str],
        start_epoch_s: int,
    ) -> None:
        pid_dir = self.proc_root / str(pid)
        pid_dir.mkdir(parents=True, exist_ok=True)
        (pid_dir / "exe").write_bytes(exe_bytes)
        (pid_dir / "cmdline").write_bytes(b"\0".join(a.encode("utf-8") for a in cmdline) + b"\0")
        (pid_dir / "environ").write_bytes(
            b"\0".join(f"{k}={v}".encode("utf-8") for k, v in env.items()) + b"\0"
        )
        # Put starttime=0 and btime=start_epoch_s; include spaces and ')' in comm to test rfind(')').
        fields = ["S"] + ["0"] * 18 + ["0"] + ["0"] * 5
        (pid_dir / "stat").write_text(f"{pid} (native link)) {' '.join(fields)}\n", encoding="utf-8")
        (self.proc_root / "stat").write_text(f"btime {start_epoch_s}\n", encoding="utf-8")

    def _run_attest(self, **overrides: object) -> dict[str, object]:
        kwargs = {
            "host": "horza",
            "worker_config": self.worker_cfg,
            "hub_config": self.hub_cfg,
            "hub_env_path": self.hub_env_path,
            "hub_binary": self.hub_binary,
            "producer_path": PRODUCER_PATH,
            "mono_commit_fn": lambda: VALID_COMMIT,
            "proc_root": self.proc_root,
            "systemctl_show_fn": lambda _svc: {"ActiveState": "active", "MainPID": str(self.pid)},
        }
        kwargs.update(overrides)
        return sra.attest(**kwargs)

    def test_valid_attestation_against_synthetic_config_and_isolated_hub(self) -> None:
        result = self._run_attest()
        self.assertEqual(result["schema"], "nativelink-spot-routing/v1")
        self.assertEqual(result["mono_commit"], VALID_COMMIT)
        self.assertEqual(result["producer_sha256"], hashlib.sha256(PRODUCER_PATH.read_bytes()).hexdigest())
        self.assertEqual(result["host"], "horza")
        self.assertEqual(result["scheduler"], "MAIN_SCHEDULER")
        self.assertEqual(result["worker_api_uri"], "grpc://rbe.dubh.org:50061")
        self.assertEqual(result["worker_config_sha256"], hashlib.sha256(self.worker_cfg.read_bytes()).hexdigest())
        self.assertEqual(result["hub_config_sha256"], hashlib.sha256(self.hub_cfg.read_bytes()).hexdigest())
        self.assertEqual(result["hub_version"], VALID_VERSION)
        self.assertEqual(
            result["property_types"],
            {k: "exact" for k in ("OSFamily", "local_only", "worker_tier", "worker-host")},
        )
        self.assertEqual(
            result["spot_spillover"],
            {
                "enabled": False,
                "spot_hosts": ["horza", "balveda"],
                "quarantined_hosts": [],
                "quarantine_on_connect": True,
            },
        )
        self.assertEqual(
            result["static_workers"],
            [{"worker-host": "headcrash", "worker_tier": "local", "local_only": "1"}],
        )
        # Strictly read-only: only GET /workers was issued.
        self.assertEqual(self.hub.requests, [("GET", "/admin/scheduler/MAIN_SCHEDULER/workers")])

    def test_real_hub_config_smoke(self) -> None:
        raw = (REPO_ROOT / "tools/remote-execution/nativelink/hub.json5").read_bytes()
        parsed = sra.resolve_env_refs(
            sra.parse_json5(raw.decode()),
            sra.parse_hub_env(self.hub_env_path.read_text()),
        )
        scheduler = next(s for s in parsed["schedulers"] if s["name"] == sra.SCHEDULER)
        while "property_modifier" in scheduler:
            scheduler = scheduler["property_modifier"]["scheduler"]
        spot = scheduler["simple"]["spot_spillover"]
        host = spot["spot_hosts"][0]
        self.hub_cfg.write_bytes(raw)
        self.worker_cfg.write_text(_worker_json5(host=host))
        result = self._run_attest(host=host)
        self.assertEqual(result["spot_spillover"], {
            **spot, "quarantined_hosts": spot.get("quarantined_hosts", []),
        })

    def test_valid_when_target_spot_connected_and_quarantined_plus_peer_spot(self) -> None:
        self.hub.workers = [
            self.static_worker,
            {
                "id": "horza-2222",
                "is_quarantined": True,
                "platform_properties": {
                    "worker-host": "horza",
                    "worker_tier": "spot",
                    "OSFamily": "linux",
                },
            },
            {
                "id": "balveda-3333",
                "platform_properties": {
                    "worker-host": "balveda",
                    "worker_tier": "spot",
                    "OSFamily": "linux",
                },
            },
        ]
        result = self._run_attest()
        self.assertEqual(
            result["static_workers"],
            [{"worker-host": "headcrash", "worker_tier": "local", "local_only": "1"}],
        )

    def test_worker_validation_failures(self) -> None:
        for bad_host in ("", "horza-1", "horza1", "Horza"):
            with self.assertRaises(sra.AttestationError, msg=bad_host):
                self._run_attest(host=bad_host)

        bad_configs = [
            (_worker_json5(name="wrong-"), "worker name prefix"),
            (_worker_json5(entrypoint="/usr/bin/true"), "action-sandbox.sh"),
            (_worker_json5(uri="http://rbe.dubh.org:50061"), "private non-LAN"),
            (_worker_json5(uri="grpc://headcrash.local:50061"), "private non-LAN"),
            (_worker_json5(uri="grpc://127.0.0.1:50061"), "private non-LAN"),
            (_worker_json5(tier=["local"]), "worker_tier"),
            (_worker_json5(tier=["spot", "local"]), "worker_tier"),
            (_worker_json5(os_family=["macos"]), "OSFamily"),
            (_worker_json5(worker_host=["horzax"]), "worker-host"),
            (_worker_json5(local_only=["1"]), "local_only"),
        ]
        for text, msg in bad_configs:
            self.worker_cfg.write_text(text, encoding="utf-8")
            with self.assertRaisesRegex(sra.AttestationError, msg):
                self._run_attest()

        sym = self.tmp / "sym-worker.json5"
        sym.symlink_to(self.worker_cfg)
        with self.assertRaisesRegex(sra.AttestationError, "symlink"):
            self._run_attest(worker_config=sym)

    def test_hub_config_and_env_failures(self) -> None:
        base_text = HUB_JSON5
        # Duplicate / missing exact property types, missing/bad spot_spillover.
        for old, new, msg in (
            ('"worker-host": "exact"', '"worker-host": "priority"', "exact"),
            ("worker_tier: \"exact\"", 'worker_tier: "priority"', "exact"),
            ("local_only: \"exact\"", 'local_only: "priority"', "exact"),
            ("quarantine_on_connect: true", "quarantine_on_connect: false", "quarantine_on_connect"),
            ('spot_hosts: ["horza", "balveda"]', 'spot_hosts: ["horzax", "balveda"]', "spot_hosts"),
            ('spot_hosts: ["horza", "balveda"]', 'spot_hosts: ["horza", "balveda"], quarantined_hosts: ["stranger"]', "subset"),
            ('spot_hosts: ["horza", "balveda"]', 'spot_hosts: ["horza", "balveda"], extra_key: true', "unexpected"),
            ("${NL_HUB_DATA}", "${NL_MISSING_VAR}", "undefined hub.env variable"),
        ):
            self.hub_cfg.write_text(base_text.replace(old, new), encoding="utf-8")
            with self.assertRaisesRegex(sra.AttestationError, msg):
                self._run_attest()

        # Duplicate JSON key must fail closed.
        self.hub_cfg.write_text(
            base_text.replace(
                "quarantine_on_connect: true,",
                "quarantine_on_connect: false,\n              quarantine_on_connect: true,",
            ),
            encoding="utf-8",
        )
        with self.assertRaisesRegex(sra.AttestationError, "duplicate JSON key"):
            self._run_attest()

        # Env-bound boolean resolves strictly.
        self.hub_cfg.write_text(
            base_text.replace("enabled: false,", 'enabled: "${NL_SPOT_ENABLED}",'),
            encoding="utf-8",
        )
        self.hub_env_path.write_text(_hub_env_text(self.hub.addr) + "NL_SPOT_ENABLED=false\n", encoding="utf-8")
        self._setup_fake_proc(
            pid=self.pid,
            exe_bytes=self.hub_binary.read_bytes(),
            cmdline=[str(self.hub_binary), str(self.hub_cfg.resolve())],
            env={**sra.parse_hub_env(self.hub_env_path.read_text(encoding="utf-8")), "NL_LOG": "json"},
            start_epoch_s=int(time.time()) + 5,
        )
        self.assertIs(self._run_attest()["spot_spillover"]["enabled"], False)  # type: ignore[index]

        self.hub_env_path.write_text(_hub_env_text(self.hub.addr) + "NL_SPOT_ENABLED=yes\n", encoding="utf-8")
        self._setup_fake_proc(
            pid=self.pid,
            exe_bytes=self.hub_binary.read_bytes(),
            cmdline=[str(self.hub_binary), str(self.hub_cfg.resolve())],
            env={**sra.parse_hub_env(self.hub_env_path.read_text(encoding="utf-8")), "NL_LOG": "json"},
            start_epoch_s=int(time.time()) + 5,
        )
        with self.assertRaisesRegex(sra.AttestationError, "must be a boolean"):
            self._run_attest()

        # Non-loopback admin listen must fail closed.
        self.hub_cfg.write_bytes(HUB_JSON5.encode("utf-8"))
        self.hub_env_path.write_text(_hub_env_text("0.0.0.0:50071"), encoding="utf-8")
        with self.assertRaisesRegex(sra.AttestationError, "loopback"):
            self._run_attest()

        # Malformed and duplicate hub.env lines fail closed.
        for bad_env, msg in (
            ("NO_EQUALS\n", "malformed"),
            (_hub_env_text(self.hub.addr) + "NL_HUB_DATA=/other\n", "duplicate"),
        ):
            self.hub_env_path.write_text(bad_env, encoding="utf-8")
            with self.assertRaisesRegex(sra.AttestationError, msg):
                self._run_attest()

    def test_running_hub_and_binary_failures(self) -> None:
        upstream_bin = self.tmp / "upstream"
        self._write_fake_binary(upstream_bin, "nativelink 1.8.6")
        with self.assertRaisesRegex(sra.AttestationError, "spinyfin fork build"):
            self._run_attest(hub_binary=upstream_bin)

        with self.assertRaisesRegex(sra.AttestationError, "not active"):
            self._run_attest(systemctl_show_fn=lambda _s: {"ActiveState": "inactive", "MainPID": "0"})

        # Running exe bytes differ from supplied binary.
        other_exe = b"different-binary"
        self._setup_fake_proc(
            pid=self.pid,
            exe_bytes=other_exe,
            cmdline=[str(self.hub_binary), str(self.hub_cfg.resolve())],
            env={**sra.parse_hub_env(self.hub_env_path.read_text(encoding="utf-8")), "NL_LOG": "json"},
            start_epoch_s=int(time.time()) + 5,
        )
        with self.assertRaisesRegex(sra.AttestationError, "binary sha256"):
            self._run_attest()

        # Cmdline points at a different hub.json5.
        self._setup_fake_proc(
            pid=self.pid,
            exe_bytes=self.hub_binary.read_bytes(),
            cmdline=[str(self.hub_binary), str(self.tmp / "other.json5")],
            env={**sra.parse_hub_env(self.hub_env_path.read_text(encoding="utf-8")), "NL_LOG": "json"},
            start_epoch_s=int(time.time()) + 5,
        )
        with self.assertRaisesRegex(sra.AttestationError, "does not load hub config"):
            self._run_attest()

        # Config modified after hub process start.
        self._setup_fake_proc(
            pid=self.pid,
            exe_bytes=self.hub_binary.read_bytes(),
            cmdline=[str(self.hub_binary), str(self.hub_cfg.resolve())],
            env={**sra.parse_hub_env(self.hub_env_path.read_text(encoding="utf-8")), "NL_LOG": "json"},
            start_epoch_s=int(self.hub_cfg.stat().st_mtime) - 60,
        )
        with self.assertRaisesRegex(sra.AttestationError, "modified after"):
            self._run_attest()

        # Replacing a config with preserved old mtime must still fail via ctime.
        replacement = self.tmp / "replacement.json5"
        replacement.write_bytes(self.hub_cfg.read_bytes())
        old_time = int(time.time()) - 120
        os.utime(replacement, (old_time, old_time))
        replacement.replace(self.hub_cfg)
        with self.assertRaisesRegex(sra.AttestationError, "modified after"):
            self._run_attest()

        # Running NL_* env differs from hub.env.
        bad_env = {**sra.parse_hub_env(self.hub_env_path.read_text(encoding="utf-8")), "NL_HUB_DATA": "/stale"}
        self._setup_fake_proc(
            pid=self.pid,
            exe_bytes=self.hub_binary.read_bytes(),
            cmdline=[str(self.hub_binary), str(self.hub_cfg.resolve())],
            env=bad_env,
            start_epoch_s=int(time.time()) + 5,
        )
        with self.assertRaisesRegex(sra.AttestationError, "NL_\\* environment"):
            self._run_attest()

    def test_worker_list_failures(self) -> None:
        cases = [
            ([], "no connected static workers"),
            (
                [{"id": "h-1", "platform_properties": {"worker-host": "headcrash", "local_only": "1"}}],
                "worker_tier",
            ),
            (
                [{"id": "h-1", "platform_properties": {"worker-host": "headcrash", "worker_tier": "local"}}],
                "local_only",
            ),
            (
                [{"id": "h-1", "platform_properties": {"worker-host": "horza", "worker_tier": "local", "local_only": "1"}}],
                "Spot host",
            ),
            (
                [self.static_worker, {**self.static_worker, "id": "headcrash-dup"}],
                "duplicate connected workers",
            ),
            (
                [self.static_worker, {"id": "rogue-1", "platform_properties": {"worker-host": "rogue", "worker_tier": "spot", "OSFamily": "linux"}}],
                "not in spot_hosts",
            ),
            (
                [self.static_worker, {"id": "horza-1", "is_quarantined": True, "platform_properties": {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "macos"}}],
                "OSFamily='linux'",
            ),
            (
                [self.static_worker, {"id": "horza-1", "is_quarantined": True, "platform_properties": {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "linux", "local_only": "1"}}],
                "local_only",
            ),
            (
                [self.static_worker, {"id": "horza-1", "platform_properties": {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "linux"}}],
                "not quarantined",
            ),
        ]
        for workers, msg in cases:
            self.hub.workers = workers
            with self.assertRaisesRegex(sra.AttestationError, msg):
                self._run_attest()

        self.hub.status = 503
        with self.assertRaisesRegex(sra.AttestationError, "HTTP 503"):
            self._run_attest()
        self.hub.status = 200
        self.hub.raw_body = b"not-json"
        with self.assertRaisesRegex(sra.AttestationError, "invalid JSON"):
            self._run_attest()
        self.hub.raw_body = b"{}"
        with self.assertRaisesRegex(sra.AttestationError, "expected list"):
            self._run_attest()

    def test_cli_failure_writes_nothing_to_stdout_and_rejects_override_flags(self) -> None:
        proc = subprocess.run(
            [
                sys.executable,
                str(PRODUCER_PATH),
                "--host", "horza",
                "--worker-config", str(self.worker_cfg),
                "--hub-config", str(self.hub_cfg),
                "--hub-env", str(self.hub_env_path),
                "--hub-binary", str(self.hub_binary),
                "--force",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(proc.stdout, "")
        self.assertIn("unrecognized arguments: --force", proc.stderr)

        bad_host_proc = subprocess.run(
            [
                sys.executable,
                str(PRODUCER_PATH),
                "--host", "bad-1",
                "--worker-config", str(self.worker_cfg),
                "--hub-config", str(self.hub_cfg),
                "--hub-env", str(self.hub_env_path),
                "--hub-binary", str(self.hub_binary),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(bad_host_proc.returncode, 0)
        self.assertEqual(bad_host_proc.stdout, "")
        self.assertIn("ERROR:", bad_host_proc.stderr)

    def test_clean_mono_commit_rejects_dirty_checkout(self) -> None:
        repo = self.tmp / "repo"
        repo.mkdir()
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        subprocess.run(["git", "-C", str(repo), "config", "user.email", "test@example.invalid"], check=True)
        subprocess.run(["git", "-C", str(repo), "config", "user.name", "Test"], check=True)
        (repo / "README.md").write_text("ok\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(repo), "add", "README.md"], check=True)
        subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "init"], check=True)
        with self.assertRaisesRegex(sra.AttestationError, "origin/main"):
            sra.get_clean_mono_commit(repo)
        subprocess.run(["git", "-C", str(repo), "update-ref", "refs/remotes/origin/main", "HEAD"], check=True)
        commit = sra.get_clean_mono_commit(repo)
        self.assertRegex(commit, r"^[0-9a-f]{40}$")
        subprocess.run(["git", "-C", str(repo), "commit", "--allow-empty", "-q", "-m", "off main"], check=True)
        with self.assertRaisesRegex(sra.AttestationError, "not contained"):
            sra.get_clean_mono_commit(repo)
        (repo / "dirty.txt").write_text("untracked\n", encoding="utf-8")
        with self.assertRaisesRegex(sra.AttestationError, "not clean"):
            sra.get_clean_mono_commit(repo)


if __name__ == "__main__":
    unittest.main()
