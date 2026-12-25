"""Unit and integration tests for gated NativeLink hub rollout, retirement, and rollback."""

import contextlib
import copy
import fcntl
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import types
import unittest
from unittest.mock import Mock, patch

REPO = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
SOURCE = REPO / "tools/remote-execution/nativelink"
sys.path.insert(0, str(SOURCE / "release"))

import bundle
import config
import controller
import data_fs
import hub_install
import install


class FakeHubRuntime:
    """In-memory service + journal adapter for deterministic hub rollout tests."""

    def __init__(self, install_dir, alerts_file=None):
        self.install_dir = Path(install_dir)
        self.alerts_file = Path(alerts_file) if alerts_file else None
        self.active = True
        self.pid = 1000
        self.exporter_up = True
        self.running_sha = None
        self.running_env_map = None
        self.journal = []
        self.events = []
        self.preflight_error = None
        self.start_hook = None
        self.exporter_restart_error = None
        self.alerts_sync_error = None
        self.data_fs_paths = []
        self.data_fs_info = {
            "source": "/dev/nvme1n1p1",
            "fstype": "ext4",
            "features": frozenset({"has_journal", "dir_index", "extent", "large_dir"}),
        }

    def preflight(self):
        self.events.append("preflight")
        if self.preflight_error:
            raise self.preflight_error

    def data_fs(self, path):
        self.data_fs_paths.append(str(path))
        return dict(self.data_fs_info, path=str(path))

    def is_active(self):
        return self.active

    def main_pid(self):
        return self.pid if self.active else 0

    def running_binary_digest(self):
        if self.running_sha is not None:
            return self.running_sha
        binary = self.install_dir / "nativelink"
        return bundle.digest(binary) if binary.is_file() else None

    def running_env(self):
        if self.running_env_map is not None:
            return dict(self.running_env_map)
        env_path = self.install_dir / "hub.env"
        return config.parse_hub_env(env_path.read_text()) if env_path.is_file() else None

    def stop(self):
        self.events.append("stop")
        self.active = False

    def start(self):
        self.events.append("start")
        self.active = True
        self.pid += 1
        self.running_sha = bundle.digest(self.install_dir / "nativelink")
        self.running_env_map = config.parse_hub_env((self.install_dir / "hub.env").read_text())
        if self.start_hook:
            self.start_hook(self.pid)
        return self.pid

    def restart_exporter(self):
        self.events.append("restart_exporter")
        if self.exporter_restart_error:
            raise self.exporter_restart_error
        self.exporter_up = True

    def exporter_active(self):
        return self.exporter_up

    def journal_cursor(self):
        return len(self.journal)

    def read_journal_since(self, cursor, since_epoch=None):
        idx = int(cursor or 0)
        return len(self.journal), list(self.journal[idx:])

    def read_alerts(self, dest_path):
        if self.alerts_file and self.alerts_file.exists():
            return self.alerts_file.read_text()
        return None

    def sync_alerts(self, candidate_path, dest_path):
        self.events.append("sync_alerts")
        if self.alerts_sync_error:
            raise self.alerts_sync_error
        if not self.alerts_file:
            return False
        desired = Path(candidate_path).read_text()
        if self.alerts_file.exists() and self.alerts_file.read_text() == desired:
            return False
        self.alerts_file.parent.mkdir(parents=True, exist_ok=True)
        self.alerts_file.write_text(desired)
        return True


def _fake_statvfs(total_bytes, used_bytes):
    block_size = 4096
    blocks = total_bytes // block_size
    used_blocks = used_bytes // block_size
    bfree = max(0, blocks - used_blocks)
    return types.SimpleNamespace(f_blocks=blocks, f_bfree=bfree, f_frsize=block_size)


class HubReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.hub_json5_text = (SOURCE / "hub.json5").read_text()
        self.fleet = config.inventory(SOURCE / "release/hosts.json")
        self.hub_cfg = config.hub_config(
            SOURCE / "release/hub.json", hub_json5_text=self.hub_json5_text
        )

    def _pack_linux(self, version="36610-" + "a" * 40, hub_bin_content="hub-bin-v2",
                    hub_cfg_override=None, exporter_extra=""):
        binaries = self.root / f"bins-{version}"
        binaries.mkdir(exist_ok=True)
        for name in ("nativelink", "release-probe", "LICENSE"):
            (binaries / name).write_text("worker-" + version)
        (binaries / "hub").mkdir(exist_ok=True)
        (binaries / "hub/nativelink").write_text(hub_bin_content)
        output = self.root / f"out-{version}"
        bundle.pack(REPO, binaries, output, version, "linux-x86_64")
        archive = output / "linux-x86_64.tar.gz"
        release = self.root / f"releases/{version}"
        bundle.unpack(archive, bundle.digest(archive), release)
        if hub_cfg_override is not None or exporter_extra:
            if hub_cfg_override is not None:
                hub_json = release / "hub.json"
                hub_json.chmod(0o644)
                hub_json.write_text(json.dumps(hub_cfg_override, indent=2) + "\n")
                (release / "hub/hub.env").write_bytes(
                    config.render_hub_env(
                        hub_cfg_override,
                        hub_json5_text=self.hub_json5_text,
                        fleet=self.fleet,
                    )
                )
            if exporter_extra:
                exp = release / "hub/worker-slots-exporter.py"
                exp.chmod(0o755)
                exp.write_text(exp.read_text() + exporter_extra)
            manifest = json.loads((release / "manifest.json").read_text())
            manifest["files"] = {name: bundle.digest(release / name) for name in manifest["files"]}
            (release / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        return archive, release

    def _setup_installed_hub(self, binary_content="hub-bin-v1", env_override=None,
                             retirements=None, alerts_content="apiVersion: 1\nold: true\n"):
        install_dir = self.root / "installed-hub"
        install_dir.mkdir(parents=True, exist_ok=True)
        data_dir = self.root / "hub-data"
        data_dir.mkdir(parents=True, exist_ok=True)
        (data_dir / "ac-content").mkdir(exist_ok=True)
        (data_dir / "ac-content/keep").write_text("ac-entry")
        cfg = copy.deepcopy(self.hub_cfg)
        cfg["install_dir"] = str(install_dir)
        cfg["data_dir"] = str(data_dir)
        cfg["watch_window_seconds"] = 0
        if retirements is not None:
            cfg["data_retirements"] = retirements
        (install_dir / "nativelink").write_text(binary_content)
        (install_dir / "nativelink").chmod(0o755)
        (install_dir / "hub.json5").write_bytes((SOURCE / "hub.json5").read_bytes())
        if env_override is not None:
            (install_dir / "hub.env").write_text(env_override)
        else:
            (install_dir / "hub.env").write_bytes(
                config.render_hub_env(cfg, hub_json5_text=self.hub_json5_text, fleet=self.fleet)
            )
        (install_dir / "worker-slots-exporter.py").write_bytes(
            (SOURCE / "worker-slots-exporter.py").read_bytes()
        )
        (install_dir / "worker-slots-exporter.py").chmod(0o755)
        (install_dir / "worker_identity.py").write_bytes(
            (SOURCE / "worker_identity.py").read_bytes()
        )
        for name in hub_install.HUB_HEALTH_SCRIPTS:
            (install_dir / name).write_bytes((SOURCE / name).read_bytes())
            (install_dir / name).chmod(0o755)
        alerts_file = self.root / "grafana/nativelink-hub.yaml"
        alerts_file.parent.mkdir(parents=True, exist_ok=True)
        alerts_file.write_text(alerts_content)
        cfg["alerts_dest"] = str(alerts_file)
        runtime = FakeHubRuntime(install_dir, alerts_file=alerts_file)
        return install_dir, data_dir, cfg, runtime, alerts_file

    def _mock_scheduler(self, hosts=("headcrash", "anaplian")):
        scheduler = Mock()
        rows = [
            {
                "id": f"{name}-worker-1",
                "max_inflight_tasks": 12,
                "running_actions": 0,
                "is_paused": False,
                "is_draining": False,
                "platform_properties": {
                    "worker-host": name,
                    "OSFamily": "linux" if name == "headcrash" else "macos",
                    "worker_tier": "local",
                    "local_only": "1",
                },
            }
            for name in hosts
        ]
        scheduler.workers.return_value = rows
        return scheduler

    def test_render_hub_env_with_fixture_and_production_invariants(self):
        # Test render_hub_env format using synthetic fixture values (not mirroring production).
        fixture = copy.deepcopy(self.hub_cfg)
        fixture.update(
            data_dir="/tmp/fixture-hub-data",
            cas_large_max_bytes=123_456_789,
            client_listen="127.0.0.1:51051",
            worker_listen="127.0.0.1:51061",
            admin_listen="127.0.0.1:51071",
            expected_workers=7,
        )
        fixture_bytes = config.render_hub_env(fixture, hub_json5_text=self.hub_json5_text)
        self.assertEqual(
            fixture_bytes,
            (
                "NL_HUB_DATA=/tmp/fixture-hub-data\n"
                "NL_HUB_CAS_LARGE_MAX_BYTES=123456789\n"
                "NL_HUB_CLIENT_LISTEN=127.0.0.1:51051\n"
                "NL_HUB_WORKER_LISTEN=127.0.0.1:51061\n"
                "NL_HUB_ADMIN_LISTEN=127.0.0.1:51071\n"
                "NL_HEALTH_EXPECTED_WORKERS=7\n"
            ).encode(),
        )
        self.assertNotIn(b"NL_HUB_CAS_MAX_BYTES", fixture_bytes)

        # Verify production hub.json + hub.json5 only through invariants.
        env_bytes = config.render_hub_env(self.hub_cfg, hub_json5_text=self.hub_json5_text)
        self.assertNotIn(b"NL_HUB_CAS_MAX_BYTES", env_bytes)
        env_map = config.parse_hub_env(env_bytes.decode())
        for var in config.hub_config_env_refs(self.hub_json5_text):
            self.assertIn(var, env_map)
        layout = config.hub_store_layout(self.hub_json5_text)
        self.assertEqual(self.hub_cfg["cas_small_max_bytes"], layout["small_cap"])
        self.assertEqual(self.hub_cfg["ac_max_bytes"], layout["ac_cap"])
        self.assertEqual(int(env_map["NL_HUB_CAS_LARGE_MAX_BYTES"]), self.hub_cfg["cas_large_max_bytes"])

    def test_metrics_wrappers_preserve_release_disk_budget_and_paths(self):
        parsed = config._parse_json5_subset(self.hub_json5_text)

        def without_metrics(value):
            if isinstance(value, list):
                return [without_metrics(item) for item in value]
            if isinstance(value, dict):
                if "cache_metrics" in value:
                    return without_metrics(value["cache_metrics"]["backend"])
                return {key: without_metrics(item) for key, item in value.items()}
            return value

        legacy = json.dumps(without_metrics(parsed))
        self.assertEqual(config.hub_store_layout(legacy),
                         config.hub_store_layout(self.hub_json5_text))
        self.assertEqual(config.render_hub_env(self.hub_cfg, hub_json5_text=legacy),
                         config.render_hub_env(self.hub_cfg, hub_json5_text=self.hub_json5_text))

    def test_hub_config_rejects_unsafe_retirements_and_bad_settings(self):
        cases = [
            ("non-loopback admin", lambda c: c.update(admin_listen="0.0.0.0:50071"), "loopback"),
            ("cap mismatch", lambda c: c.update(cas_small_max_bytes=123), "differs from hub.json5"),
            ("ac cap mismatch", lambda c: c.update(ac_max_bytes=123), "differs from hub.json5"),
            ("path traversal", lambda c: c.update(data_retirements=[{"id": "r1", "paths": ["../etc"]}]), "Unsafe hub data retirement"),
            ("nested slash", lambda c: c.update(data_retirements=[{"id": "r1", "paths": ["a/b"]}]), "Unsafe hub data retirement"),
            ("active store without opt-in", lambda c: c.update(data_retirements=[{"id": "r1", "paths": ["cas-zstd-small-content-v1"]}]), "allow_active_reset"),
            ("ac-content without opt-in", lambda c: c.update(data_retirements=[{"id": "r1", "paths": ["ac-content"]}]), "allow_active_reset"),
            ("duplicate retirement id", lambda c: c.update(data_retirements=[{"id": "r1", "paths": ["cas-tmp"]}, {"id": "r1", "paths": ["cas-content"]}]), "duplicate"),
        ]
        for label, mutate, pattern in cases:
            with self.subTest(case=label):
                bad = copy.deepcopy(self.hub_cfg)
                mutate(bad)
                with self.assertRaisesRegex(ValueError, pattern):
                    config.hub_config(bad, hub_json5_text=self.hub_json5_text)

        # Explicit allow_active_reset=True is accepted for deliberate cold resets.
        reset_ok = copy.deepcopy(self.hub_cfg)
        reset_ok["data_retirements"] = [
            {"id": "cold-reset", "paths": ["cas-zstd-small-content-v1"], "allow_active_reset": True}
        ]
        config.hub_config(reset_ok, hub_json5_text=self.hub_json5_text)

    def test_linux_bundle_includes_checksummed_hub_env_config_and_alerts(self):
        _, release = self._pack_linux()
        manifest = bundle.verify(release)
        for name in (
            "hub.json",
            "hub/nativelink",
            "hub/hub.json5",
            "hub/hub.env",
            "hub/worker-slots-exporter.py",
            "hub/worker_identity.py",
            "hub/nativelink-hub-alerts.yaml",
        ):
            self.assertIn(name, manifest["files"])
        self.assertEqual(
            (release / "hub/hub.env").read_bytes(),
            config.render_hub_env(self.hub_cfg, hub_json5_text=self.hub_json5_text, fleet=self.fleet),
        )
        (release / "hub/hub.env").write_text("tampered\n")
        with self.assertRaisesRegex(ValueError, "Checksum mismatch"):
            bundle.verify(release)

    def test_disk_budget_credits_retired_dirs_counts_active_once_and_fails_closed(self):
        data_dir = self.root / "budget-data"
        data_dir.mkdir()
        for rel in ("cas-content", "cas-tmp", "ac-content", "cas-zstd-small-content-v1", "cas-zstd-large-content-v1"):
            (data_dir / rel).mkdir()
        layout = config.hub_store_layout(self.hub_json5_text)
        fs_total = 3_936_818_806_784

        # First rollout with 3.73 TB old raw CAS being retired: passes (<95%).
        sizes = {
            str(data_dir / "cas-content"): 3_734_750_000_000,
            str(data_dir / "cas-tmp"): 1_560_000_000,
            str(data_dir / "ac-content"): 5_200_000_000,
        }
        retire = [{"id": "retire-raw", "paths": ["cas-content", "cas-tmp"]}]
        report = hub_install.check_disk_budget(
            data_dir, self.hub_cfg, layout, retire,
            statvfs_fn=lambda _: _fake_statvfs(fs_total, 3_743_940_000_000),
            du_fn=lambda p: sizes.get(str(p), 0),
        )
        self.assertTrue(report["ok"], report)
        self.assertLessEqual(report["projected"], report["limit"])

        # Without retiring cas-content, projected usage explodes past 95% -> fails closed.
        no_retire = hub_install.check_disk_budget(
            data_dir, self.hub_cfg, layout, [],
            statvfs_fn=lambda _: _fake_statvfs(fs_total, 3_743_940_000_000),
            du_fn=lambda p: sizes.get(str(p), 0),
        )
        self.assertFalse(no_retire["ok"])

        # Subsequent rollout with warm zstd CAS (300 GB small + 3.4 TB large + 20 GB AC):
        # active stores are counted once, not double-counted.
        warm_sizes = {
            str(data_dir / "cas-zstd-small-content-v1"): 300_000_000_000,
            str(data_dir / "cas-zstd-large-content-v1"): 3_400_000_000_000,
            str(data_dir / "ac-content"): 20_000_000_000,
        }
        warm = hub_install.check_disk_budget(
            data_dir, self.hub_cfg, layout, [],
            statvfs_fn=lambda _: _fake_statvfs(fs_total, 3_723_000_000_000),
            du_fn=lambda p: warm_sizes.get(str(p), 0),
        )
        self.assertTrue(warm["ok"], warm)

        # Excessive large cap (>95%) fails closed.
        oversized = copy.deepcopy(self.hub_cfg)
        oversized["cas_large_max_bytes"] = 3_500_000_000_000
        bad = hub_install.check_disk_budget(
            data_dir, oversized, layout, [],
            statvfs_fn=lambda _: _fake_statvfs(fs_total, 3_723_000_000_000),
            du_fn=lambda p: warm_sizes.get(str(p), 0),
        )
        self.assertFalse(bad["ok"])

        # Colocated worker sharing the same st_dev budgets max(store_cap, existing_worker)
        # across empty, partly full, full, and over-cap worker caches without dropping existing bytes.
        worker_dir = self.root / "shared-worker"
        worker_dir.mkdir()
        worker_cap = 150_000_000_000
        for label, existing_worker, expected_budget, expected_reserve in (
            ("empty", 0, worker_cap, worker_cap),
            ("partly-full", 60_000_000_000, worker_cap, 90_000_000_000),
            ("full", worker_cap, worker_cap, 0),
            ("over-cap", 200_000_000_000, 200_000_000_000, 0),
        ):
            with self.subTest(shared_worker=label):
                sizes_with_worker = dict(warm_sizes, **{str(worker_dir): existing_worker})
                shared = hub_install.check_disk_budget(
                    data_dir, self.hub_cfg, layout, [],
                    worker_host={"data": str(worker_dir), "store_cap": worker_cap},
                    statvfs_fn=lambda _, ew=existing_worker: _fake_statvfs(fs_total, 3_723_000_000_000 + ew),
                    du_fn=lambda p, m=sizes_with_worker: m.get(str(p), 0),
                )
                self.assertTrue(shared["same_fs_worker"])
                self.assertEqual(shared["existing_worker"], existing_worker)
                self.assertEqual(shared["worker_budget"], expected_budget)
                self.assertEqual(shared["worker_reserve"], expected_reserve)
                self.assertEqual(
                    shared["other_usage"],
                    shared["fs_used"] - 3_720_000_000_000 - existing_worker,
                )
                self.assertEqual(
                    shared["projected"],
                    shared["small_budget"]
                    + shared["large_budget"]
                    + shared["ac_budget"]
                    + shared["staging_reserve"]
                    + expected_budget
                    + shared["other_usage"],
                )
                self.assertFalse(shared["ok"])

        # Worker on a separate filesystem (/mnt/ssd vs /mnt/cache) adds 0 budget.
        separate = hub_install.check_disk_budget(
            data_dir, self.hub_cfg, layout, [],
            worker_host={"data": str(worker_dir), "store_cap": worker_cap},
            statvfs_fn=lambda _: _fake_statvfs(fs_total, 3_723_000_000_000),
            du_fn=lambda p: warm_sizes.get(str(p), 0),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
        )
        self.assertFalse(separate["same_fs_worker"])
        self.assertEqual(separate["worker_budget"], 0)
        self.assertEqual(separate["worker_reserve"], 0)
        self.assertTrue(separate["ok"])

    def test_bytestream_error_classifier_catches_all_2026_12_11_classes_and_ignores_not_found(self):
        def jline(fields, level="ERROR", target="nativelink_service::bytestream_server"):
            return json.dumps({"timestamp": "2026-12-11T22:04:30Z", "level": level, "target": target, "fields": fields})

        cases = [
            (jline({"error": 'code: \'Internal error\', message: "Error receiving first message in stream : Could not unwrap first stream message"'}),
             "error_receiving_first_message"),
            (jline({"error": 'code: \'Deadline expired before operation could complete\', message: "Compressed upload idle timeout (60s) elapsed waiting for the next WriteRequest : In ByteStreamServer::write_compressed"'}),
             "compressed_upload_idle_timeout"),
            (jline({"error": 'code: \'Client specified an invalid argument\', message: "Expected WriteRequest struct in stream (got None) : In ByteStreamServer::write_compressed"'}),
             "expected_write_request_struct"),
            (jline({"error": 'code: \'Client specified an invalid argument\', message: "Zstd decode failed in zstd store staging: decoded output exceeded digest size 10779 in zstd store : In ByteStreamServer::write_compressed"'}),
             "zstd_decode_failed_staging"),
            (jline({"error": 'code: \'Deadline expired before operation could complete\', message: "Upload deadline exceeded : In ByteStreamServer::write"'}),
             "bytestream_deadline_expired"),
            # Cold-cache NotFound is expected and must NOT trigger rollback.
            (jline({"response": 'Error { code: NotFound, messages: ["abc-123 not found in filesystem store here"] }'}),
             None),
            # Non-ByteStream deadline message is not a ByteStream failure.
            (jline({"message": "Deadline expired before operation could complete"}, target="nativelink_scheduler::simple_scheduler"),
             None),
        ]
        for line, expected in cases:
            with self.subTest(expected=expected):
                self.assertEqual(hub_install.classify_bytestream_error(line), expected)

    def test_clean_noop_deploy_skips_restart_when_bytes_match_and_retirements_absent(self):
        install_dir, data_dir, cfg, runtime, alerts_file = self._setup_installed_hub(
            binary_content="hub-bin-same",
            retirements=[{"id": "2026-12-14-raw-cas", "paths": ["cas-content", "cas-tmp"]}],
        )
        _, release = self._pack_linux(
            version="36603-" + "a" * 40,
            hub_bin_content="hub-bin-same",
            hub_cfg_override=cfg,
        )
        scheduler = self._mock_scheduler()
        inst = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=scheduler,
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_200_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+zstd",
            sleep_fn=lambda _: None,
        )
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            inst.deploy()
        out = stdout.getvalue()
        self.assertIn("preflight hub binary unchanged", out)
        self.assertIn("preflight hub config unchanged: hub.json5", out)
        self.assertIn("preflight hub config unchanged: hub.env", out)
        self.assertIn("ABSENT (no-op)", out)
        self.assertIn("skipped hub restart", out)
        self.assertNotIn("stop", runtime.events)
        self.assertNotIn("start", runtime.events)
        self.assertIn("sync_alerts", runtime.events)
        self.assertTrue((data_dir / "ac-content/keep").exists())
        saved = json.loads(inst.state_path.read_text())
        self.assertEqual(saved["version"], "36603-" + "a" * 40)
        self.assertEqual(saved["build_number"], 36603)
        self.assertIn("2026-12-14-raw-cas", saved["applied_retirements"])

    def _script_rollout(self, *, restart=False):
        self.script_release_number = getattr(self, "script_release_number", 36610) + 1
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(
            binary_content="hub-bin-same", retirements=[],
        )
        _, release = self._pack_linux(
            version=f"{self.script_release_number}-" + "a" * 40,
            hub_bin_content="hub-bin-new" if restart else "hub-bin-same",
            hub_cfg_override=cfg,
        )
        inst = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+test",
            sleep_fn=lambda _: None,
        )
        return inst, runtime, install_dir

    def test_script_only_upgrade_is_executable_without_restarts_and_rolls_back(self):
        for name in hub_install.HUB_HEALTH_SCRIPTS:
            with self.subTest(script=name):
                inst, runtime, install_dir = self._script_rollout()
                path = install_dir / name
                old = b"#!/bin/bash\necho old-installed-check\n"
                path.write_bytes(old)
                path.chmod(0o644)
                stdout = io.StringIO()
                with contextlib.redirect_stdout(stdout):
                    inst.deploy()
                self.assertIn(f"--- preflight hub diff ({name})", stdout.getvalue())
                self.assertEqual(path.read_bytes(), (SOURCE / name).read_bytes())
                self.assertEqual(path.stat().st_mode & 0o777, 0o755)
                self.assertNotIn("stop", runtime.events)
                self.assertNotIn("start", runtime.events)
                self.assertNotIn("restart_exporter", runtime.events)
                previous_aux = inst.state["previous_aux"]
                self.assertIsNone(inst.state["previous"])
                self.assertEqual((Path(previous_aux["directory"]) / name).read_bytes(), old)
                # A retry must not replace the rollback point with the new scripts.
                inst.deploy()
                self.assertEqual(inst.state["previous_aux"], previous_aux)
                inst.rollback()
                self.assertEqual(path.read_bytes(), old)
                self.assertNotIn("stop", runtime.events)
                self.assertNotIn("start", runtime.events)

    def test_core_upgrade_then_script_only_upgrade_preserves_core_rollback_and_cleans_old_aux(self):
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(
            binary_content="hub-bin-a", retirements=[],
        )
        script_path = install_dir / "hub-health.sh"
        old_script_a = b"#!/bin/bash\necho health-a\n"
        script_path.write_bytes(old_script_a)
        script_path.chmod(0o755)
        def make_inst(release):
            return hub_install.HubInstallation(
                release, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
                run_probe=False,
                status_get_fn=lambda *_, **__: (200, "ok"),
                statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
                st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
                version_fn=lambda _: "nativelink 1.8.6+test",
                sleep_fn=lambda _: None,
            )

        # Core upgrade A -> B.
        _, release_b = self._pack_linux(
            version="36700-" + "b" * 40,
            hub_bin_content="hub-bin-b",
            hub_cfg_override=cfg,
        )
        make_inst(release_b).deploy()
        state_after_b = json.loads((install_dir / "hub-release-state.json").read_text())
        core_prev = state_after_b["previous"]
        self.assertTrue(Path(core_prev["directory"]).is_dir())
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-b")

        # Script-only upgrade B -> C (same core binary, new health script).
        _, release_c = self._pack_linux(
            version="36701-" + "c" * 40,
            hub_bin_content="hub-bin-b",
            hub_cfg_override=cfg,
        )
        cand_c_script = release_c / "hub/hub-health.sh"
        cand_c_script.chmod(0o755)
        script_c = cand_c_script.read_bytes() + b"# c\n"
        cand_c_script.write_bytes(script_c)
        manifest_c = json.loads((release_c / "manifest.json").read_text())
        manifest_c["files"]["hub/hub-health.sh"] = bundle.digest(cand_c_script)
        (release_c / "manifest.json").write_text(json.dumps(manifest_c, indent=2) + "\n")

        runtime.events.clear()
        make_inst(release_c).deploy()
        self.assertNotIn("stop", runtime.events)
        self.assertNotIn("start", runtime.events)
        self.assertEqual(script_path.read_bytes(), script_c)
        state_after_c = json.loads((install_dir / "hub-release-state.json").read_text())
        self.assertEqual(state_after_c["previous"], core_prev)
        self.assertTrue(Path(core_prev["directory"]).is_dir())
        self.assertEqual(state_after_c["previous_aux_release"], str(release_b))
        aux_snap_c = state_after_c["previous_aux"]

        # Second script-only upgrade C -> D cleans up superseded aux snapshot from C.
        _, release_d = self._pack_linux(
            version="36702-" + "d" * 40,
            hub_bin_content="hub-bin-b",
            hub_cfg_override=cfg,
        )
        cand_d_script = release_d / "hub/hub-health.sh"
        cand_d_script.chmod(0o755)
        script_d = cand_c_script.read_bytes() + b"# d\n"
        cand_d_script.write_bytes(script_d)
        manifest_d = json.loads((release_d / "manifest.json").read_text())
        manifest_d["files"]["hub/hub-health.sh"] = bundle.digest(cand_d_script)
        (release_d / "manifest.json").write_text(json.dumps(manifest_d, indent=2) + "\n")

        make_inst(release_d).deploy()
        state_after_d = json.loads((install_dir / "hub-release-state.json").read_text())
        self.assertEqual(state_after_d["previous"], core_prev)
        self.assertTrue(Path(core_prev["directory"]).is_dir())
        self.assertFalse(Path(aux_snap_c["directory"]).exists())
        self.assertEqual(state_after_d["previous_aux_release"], str(release_c))

        # First rollback restores C's script without restarting the hub.
        runtime.events.clear()
        make_inst(release_d).rollback()
        self.assertNotIn("stop", runtime.events)
        self.assertNotIn("start", runtime.events)
        self.assertEqual(script_path.read_bytes(), script_c)
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-b")
        state_after_rb1 = json.loads((install_dir / "hub-release-state.json").read_text())
        self.assertEqual(state_after_rb1["previous"], core_prev)
        self.assertNotIn("previous_aux", state_after_rb1)

        # Second rollback restores A's binary and script with a hub restart.
        runtime.events.clear()
        make_inst(release_c).rollback()
        self.assertEqual([e for e in runtime.events if e in ("stop", "start")], ["stop", "start"])
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-a")
        self.assertEqual(script_path.read_bytes(), old_script_a)

    def test_core_upgrade_and_rollback_restore_hand_installed_health_scripts(self):
        inst, _, install_dir = self._script_rollout(restart=True)
        for name in hub_install.HUB_HEALTH_SCRIPTS:
            (install_dir / name).write_text(f"old {name}\n")
        inst.deploy()
        for name in hub_install.HUB_HEALTH_SCRIPTS:
            self.assertEqual((install_dir / name).read_bytes(), (SOURCE / name).read_bytes())
        inst.rollback()
        for name in hub_install.HUB_HEALTH_SCRIPTS:
            self.assertEqual((install_dir / name).read_text(), f"old {name}\n")

    def test_rollback_after_aux_upgrade_recovers_previous_core_when_hub_unhealthy(self):
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(
            binary_content="hub-bin-a", retirements=[],
        )
        script_path = install_dir / "hub-health.sh"
        old_script_a = b"#!/bin/bash\necho health-a\n"
        script_path.write_bytes(old_script_a)
        script_path.chmod(0o755)
        hub_unhealthy = False

        def status_get(*_, **__):
            if hub_unhealthy and (install_dir / "nativelink").read_text() == "hub-bin-b":
                return (503, "unhealthy")
            return (200, "ok")

        def make_inst(release):
            return hub_install.HubInstallation(
                release, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
                run_probe=False,
                status_get_fn=status_get,
                statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
                st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
                version_fn=lambda _: "nativelink 1.8.6+test",
                sleep_fn=lambda _: None,
            )

        # Core upgrade A -> B.
        _, release_b = self._pack_linux(
            version="36710-" + "b" * 40,
            hub_bin_content="hub-bin-b",
            hub_cfg_override=cfg,
        )
        make_inst(release_b).deploy()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-b")

        # Script-only upgrade B -> C (same core binary, new health script).
        _, release_c = self._pack_linux(
            version="36711-" + "c" * 40,
            hub_bin_content="hub-bin-b",
            hub_cfg_override=cfg,
        )
        cand_c_script = release_c / "hub/hub-health.sh"
        cand_c_script.chmod(0o755)
        script_c = cand_c_script.read_bytes() + b"# c\n"
        cand_c_script.write_bytes(script_c)
        manifest_c = json.loads((release_c / "manifest.json").read_text())
        manifest_c["files"]["hub/hub-health.sh"] = bundle.digest(cand_c_script)
        (release_c / "manifest.json").write_text(json.dumps(manifest_c, indent=2) + "\n")
        make_inst(release_c).deploy()
        state_before_rb = json.loads((install_dir / "hub-release-state.json").read_text())
        self.assertIn("previous_aux", state_before_rb)

        # Hub becomes unhealthy while B is installed; rollback must reach A.
        hub_unhealthy = True
        runtime.events.clear()
        make_inst(release_c).rollback()
        self.assertEqual([e for e in runtime.events if e in ("stop", "start")], ["stop", "start"])
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-a")
        self.assertEqual(script_path.read_bytes(), old_script_a)
        state_after_rb = json.loads((install_dir / "hub-release-state.json").read_text())
        self.assertNotIn("previous_aux", state_after_rb)
        self.assertNotIn("previous_aux_release", state_after_rb)

    def test_legacy_installation_and_snapshot_without_optional_files_are_accepted(self):
        for restart in (False, True):
            with self.subTest(restart=restart):
                inst, runtime, install_dir = self._script_rollout(restart=restart)
                for name in hub_install.HUB_OPTIONAL_SNAPSHOT_FILES:
                    (install_dir / name).unlink()
                old_snapshot = inst.snapshot()
                inst.check_snapshot(old_snapshot)
                inst.deploy()
                for name in hub_install.HUB_OPTIONAL_SNAPSHOT_FILES:
                    self.assertEqual((install_dir / name).read_bytes(), (inst.release / "hub" / name).read_bytes())
                # Old snapshots cannot restore files they never recorded; retain the
                # installed helper, as for worker_identity.py before health scripts.
                runtime.events.clear()
                inst.rollback()
                if restart:
                    self.assertEqual([e for e in runtime.events if e in ("stop", "start")], ["stop", "start"])
                else:
                    self.assertNotIn("stop", runtime.events)
                    self.assertNotIn("start", runtime.events)
                self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-same")
                for name in hub_install.HUB_OPTIONAL_SNAPSHOT_FILES:
                    path = install_dir / name
                    self.assertTrue(path.is_file(), f"Expected optional file retained: {name}")
                    self.assertEqual(path.read_bytes(), (inst.release / "hub" / name).read_bytes())

    def test_new_bundle_requires_health_scripts_and_verifies_their_checksums(self):
        for name in hub_install.HUB_HEALTH_SCRIPTS:
            for missing in (False, True):
                with self.subTest(script=name, missing=missing):
                    inst, runtime, _ = self._script_rollout()
                    path = inst.release / "hub" / name
                    path.chmod(0o755)
                    original = path.read_bytes()
                    manifest_path = inst.release / "manifest.json"
                    original_manifest = manifest_path.read_bytes()
                    if missing:
                        path.unlink()
                        manifest = json.loads(original_manifest)
                        del manifest["files"][f"hub/{name}"]
                        manifest_path.write_text(json.dumps(manifest))
                    else:
                        path.write_bytes(original + b"# corrupted\n")
                    with self.assertRaises((ValueError, RuntimeError)) as error:
                        inst.deploy()
                    self.assertIn(name, str(error.exception))
                    self.assertNotIn("stop", runtime.events)
                    path.write_bytes(original)
                    manifest_path.write_bytes(original_manifest)

    def test_script_only_verification_failure_restores_previous_copy(self):
        inst, runtime, install_dir = self._script_rollout()
        path = install_dir / "hub-health.sh"
        old = b"#!/bin/bash\necho old\n"
        path.write_bytes(old)
        with patch.object(
            inst, "_verify_hub_up_and_workers", side_effect=[RuntimeError("probe failed"), []]
        ):
            with self.assertRaisesRegex(install.RestoredAfterFailure, "probe failed"):
                inst.deploy()
        self.assertEqual(path.read_bytes(), old)
        self.assertNotIn("pending", json.loads(inst.state_path.read_text()))
        self.assertNotIn("stop", runtime.events)
        self.assertNotIn("start", runtime.events)

    def test_installed_health_check_does_not_count_spot_as_missing_static_worker(self):
        inst, _, install_dir = self._script_rollout()
        (install_dir / "hub-health.sh").write_text("#!/bin/bash\necho 'healthy: 13/13 workers'\n")
        inst.deploy()
        fixtures = self.root / "health-fixtures"
        fixtures.mkdir()
        static_hosts = [f"static-{i}" for i in range(13)]
        workers = self._mock_scheduler(hosts=static_hosts[:-1]).workers()
        for worker in workers:
            worker["platform_properties"]["OSFamily"] = "linux"
        spot = copy.deepcopy(workers[0])
        spot["id"] = "horza-worker-1"
        spot["platform_properties"].update({"worker-host": "horza", "worker_tier": "spot", "local_only": "0"})
        workers.append(spot)
        (fixtures / "workers").write_text(json.dumps(workers))
        (fixtures / "demand").write_text("[]")
        (fixtures / "status").write_text('[{"status":{"Ok":{"message":"healthy"}}}]')
        log = fixtures / "hub.log"
        log.write_text("")
        curl = fixtures / "curl"
        curl.write_text(
            "#!/usr/bin/env python3\n"
            "import os, pathlib, sys\n"
            "args = sys.argv[1:]\n"
            "body = pathlib.Path(os.environ['HUB_FIXTURES']) / args[-1].rsplit('/', 1)[-1]\n"
            "pathlib.Path(args[args.index('--output') + 1]).write_bytes(body.read_bytes())\n"
            "print('200', end='')\n"
        )
        curl.chmod(0o755)
        env = {k: v for k, v in os.environ.items() if not k.startswith("NL_HEALTH_")}
        env.update(config.parse_hub_env((install_dir / "hub.env").read_text()))
        env.update({
            "PATH": f"{fixtures}:{env['PATH']}", "HUB_FIXTURES": str(fixtures),
            "NL_HEALTH_STATIC_WORKERS": ",".join(static_hosts),
            "NL_HEALTH_EXPECTED_WORKERS": "13", "NL_HEALTH_EPHEMERAL_WORKERS": "horza",
            "NL_HEALTH_EPHEMERAL_SPECS": "horza:linux-x86_64:12",
        })
        result = subprocess.run(
            [str(install_dir / "hub-health.sh"), "--log-file", str(log)],
            env=env, capture_output=True, text=True, check=False,
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("UNHEALTHY: 12 of 13 workers are connected (missing: static-12)", result.stdout)
        self.assertIn("12/13 workers", result.stdout)
        self.assertIn("(+1 spot:", result.stdout)

    def test_deploy_retires_declared_dirs_once_preserves_ac_and_commits(self):
        install_dir, data_dir, cfg, runtime, alerts_file = self._setup_installed_hub(
            binary_content="hub-bin-old",
            env_override=(
                f"NL_HUB_DATA={self.root / 'hub-data'}\n"
                "NL_HUB_CAS_MAX_BYTES=3734977866444\n"
                "NL_HUB_CLIENT_LISTEN=0.0.0.0:50051\n"
                "NL_HUB_WORKER_LISTEN=0.0.0.0:50061\n"
                "NL_HUB_ADMIN_LISTEN=127.0.0.1:50071\n"
                "NL_HEALTH_EXPECTED_WORKERS=13\n"
            ),
            retirements=[{"id": "2026-12-14-raw-cas", "paths": ["cas-content", "cas-tmp", "already-gone"]}],
        )
        (data_dir / "cas-content").mkdir()
        (data_dir / "cas-content/blob").write_text("old-raw")
        (data_dir / "cas-tmp").mkdir()
        (data_dir / "cas-tmp/tmpblob").write_text("old-tmp")
        (data_dir / "unrelated-dir").mkdir()
        (data_dir / "unrelated-dir/keep").write_text("untouched")

        _, release = self._pack_linux(
            version="36610-" + "b" * 40,
            hub_bin_content="hub-bin-new",
            hub_cfg_override=cfg,
        )
        scheduler = self._mock_scheduler()
        inst = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=scheduler,
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 3_740_000_000_000),
            du_fn=lambda p: 3_734_000_000_000 if Path(p).name == "cas-content" else 0,
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda p: "nativelink 1.8.6+new" if "36610" in str(p) else "nativelink 1.8.6+old",
            sleep_fn=lambda _: None,
        )
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            inst.deploy()
        out = stdout.getvalue()
        self.assertIn("NOTICE: Restarting the NativeLink hub interrupts in-flight remote actions", out)
        self.assertIn("-installed: nativelink 1.8.6+old", out)
        self.assertIn("+candidate: nativelink 1.8.6+new", out)
        self.assertIn("-NL_HUB_CAS_MAX_BYTES=3734977866444", out)
        self.assertIn("+NL_HUB_CAS_LARGE_MAX_BYTES=3400000000000", out)
        self.assertIn("DELETE", out)
        self.assertIn("ABSENT (no-op)", out)
        self.assertEqual(runtime.events[:4], ["preflight", "stop", "start", "restart_exporter"])
        self.assertFalse((data_dir / "cas-content").exists())
        self.assertFalse((data_dir / "cas-tmp").exists())
        self.assertTrue((data_dir / "ac-content/keep").exists())
        self.assertTrue((data_dir / "unrelated-dir/keep").exists())
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-new")
        self.assertIn("NL_HUB_CAS_LARGE_MAX_BYTES=3400000000000", (install_dir / "hub.env").read_text())
        self.assertEqual(
            alerts_file.read_text(),
            (REPO / "tools/remote-execution/grafana/alerting/nativelink-hub.yaml").read_text(),
        )

        # Next release must NOT re-apply an already-committed retirement ID.
        (data_dir / "cas-content").mkdir()
        (data_dir / "cas-content/recreated").write_text("must-stay")
        _, release2 = self._pack_linux(
            version="36611-" + "c" * 40,
            hub_bin_content="hub-bin-v3",
            hub_cfg_override=cfg,
        )
        inst2 = hub_install.HubInstallation(
            release2, cfg, self.fleet, runtime, scheduler=scheduler,
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+v3",
            sleep_fn=lambda _: None,
        )
        inst2.deploy()
        self.assertTrue((data_dir / "cas-content/recreated").exists())

    def test_bytestream_error_in_watch_window_triggers_automatic_rollback_and_reports_counts(self):
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-good")
        old_env = (install_dir / "hub.env").read_text()
        _, release = self._pack_linux(
            version="36620-" + "d" * 40,
            hub_bin_content="hub-bin-bad",
            hub_cfg_override=cfg,
        )
        starts = []

        def on_start(pid):
            starts.append(pid)
            if len(starts) == 1:
                runtime.journal.append(json.dumps({
                    "timestamp": "2026-12-14T22:00:01Z",
                    "level": "ERROR",
                    "target": "nativelink_service::bytestream_server",
                    "fields": {"response": 'Error { code: NotFound, messages: ["x not found in filesystem store here"] }'},
                }))
                runtime.journal.append(json.dumps({
                    "timestamp": "2026-12-14T22:00:02Z",
                    "level": "ERROR",
                    "target": "nativelink_service::bytestream_server",
                    "fields": {"error": 'code: \'Internal error\', message: "Error receiving first message in stream : Could not unwrap first stream message"'},
                }))
                runtime.journal.append(json.dumps({
                    "timestamp": "2026-12-14T22:00:03Z",
                    "level": "ERROR",
                    "target": "nativelink_service::bytestream_server",
                    "fields": {"error": 'code: \'Client specified an invalid argument\', message: "Zstd decode failed in zstd store staging: decoded output exceeded digest size 100"'},
                }))

        runtime.start_hook = on_start
        inst = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+test",
            sleep_fn=lambda _: None,
        )
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaisesRegex(
                install.RestoredAfterFailure,
                "error_receiving_first_message=1.*zstd_decode_failed_staging=1",
            ):
                inst.deploy()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-good")
        self.assertEqual((install_dir / "hub.env").read_text(), old_env)
        saved = json.loads(inst.state_path.read_text())
        self.assertNotIn("pending", saved)
        self.assertIn("ByteStream verification failed with 2 error(s)", stderr.getvalue())
        self.assertEqual(len(starts), 2)

    def test_failed_preflight_never_stops_hub_or_deletes_data(self):
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(
            binary_content="hub-bin-good",
            retirements=[{"id": "r1", "paths": ["cas-content"]}],
        )
        (data_dir / "cas-content").mkdir()
        (data_dir / "cas-content/blob").write_text("keep")
        _, release = self._pack_linux(version="36630-" + "e" * 40, hub_bin_content="hub-bin-new", hub_cfg_override=cfg)
        inst = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
            run_probe=False,
            statvfs_fn=lambda _: _fake_statvfs(1_000_000_000_000, 900_000_000_000),
            version_fn=lambda _: "nativelink 1.8.6+test",
        )
        with self.assertRaisesRegex(RuntimeError, "Hub disk budget exceeded"):
            inst.deploy()
        self.assertNotIn("stop", runtime.events)
        self.assertTrue((data_dir / "cas-content/blob").exists())
        self.assertFalse(inst.state_path.exists())

    def test_manual_rollback_and_recover_pending_restore_previous_hub(self):
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        _, rel1 = self._pack_linux(version="36640-" + "a" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg)
        scheduler = self._mock_scheduler()
        inst = hub_install.HubInstallation(
            rel1, cfg, self.fleet, runtime, scheduler=scheduler,
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+test",
            sleep_fn=lambda _: None,
        )
        inst.deploy()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v2")

        # Explicit rollback restores v1, and repeating stays on v1.
        for _ in range(2):
            hub_install.HubInstallation(
                rel1, cfg, self.fleet, runtime, scheduler=scheduler,
                run_probe=False,
                status_get_fn=lambda *_, **__: (200, "ok"),
                version_fn=lambda _: "nativelink 1.8.6+test",
                sleep_fn=lambda _: None,
            ).rollback()
            self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v1")

        # Simulated crash leaving pending fence blocks next deploy until recover_pending runs.
        snap = inst.snapshot()
        state = json.loads(inst.state_path.read_text())
        state["pending"] = snap
        state["pending_release"] = str(rel1)
        install.save(inst.state_path, state)
        (install_dir / "nativelink").write_text("partial-write")
        with self.assertRaisesRegex(RuntimeError, "Interrupted hub transaction"):
            hub_install.HubInstallation(
                rel1, cfg, self.fleet, runtime, scheduler=scheduler,
                run_probe=False,
                version_fn=lambda _: "nativelink 1.8.6+test",
            ).deploy()
        hub_install.HubInstallation(
            rel1, cfg, self.fleet, runtime, scheduler=scheduler,
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            version_fn=lambda _: "nativelink 1.8.6+test",
            sleep_fn=lambda _: None,
        ).recover_pending()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v1")
        self.assertNotIn("pending", json.loads(inst.state_path.read_text()))

    def test_controller_hub_rollout_cross_fences_and_clears_on_auto_restore(self):
        hub_state = self.root / "hub-pending.json"
        worker_state = self.root / "pending.json"
        release = Path(self.hub_cfg["install_dir"]) / ("releases/36650-" + "a" * 40)

        # Worker pending blocks hub rollout before preflight.
        worker_state.write_text('{"host":"anaplian"}\n')
        transport = Mock()
        with self.assertRaisesRegex(RuntimeError, "Interrupted worker rollout"):
            controller.rollout_hub(self.hub_cfg, release, transport, hub_state, worker_state)
        transport.hub_install.assert_not_called()
        worker_state.unlink()

        # Preflight failure never writes hub-pending.json.
        transport.hub_install.side_effect = subprocess.CalledProcessError(1, "ssh")
        with self.assertRaises(subprocess.CalledProcessError):
            controller.rollout_hub(self.hub_cfg, release, transport, hub_state, worker_state)
        self.assertFalse(hub_state.exists())

        # DeployRestoredError clears hub-pending.json so the owner can retry cleanly.
        transport.hub_install.side_effect = [None, controller.DeployRestoredError("restored")]
        with self.assertRaises(controller.DeployRestoredError):
            controller.rollout_hub(self.hub_cfg, release, transport, hub_state, worker_state)
        self.assertFalse(hub_state.exists())

        # HubAlertsSyncFailed also clears hub-pending.json (hub is committed and healthy)
        # while still failing the step loudly.
        transport.hub_install.side_effect = [None, controller.HubAlertsSyncFailed("alerts failed")]
        with self.assertRaises(controller.HubAlertsSyncFailed):
            controller.rollout_hub(self.hub_cfg, release, transport, hub_state, worker_state)
        self.assertFalse(hub_state.exists())

        # Unrecovered failure keeps hub-pending.json and rollback_hub recovers it.
        transport.hub_install.side_effect = [None, RuntimeError("ssh dropped")]
        with self.assertRaisesRegex(RuntimeError, "ssh dropped"):
            controller.rollout_hub(self.hub_cfg, release, transport, hub_state, worker_state)
        self.assertTrue(hub_state.exists())
        recorded_tx_id = json.loads(hub_state.read_text())["tx_id"]

        transport.hub_install.reset_mock()
        transport.hub_install.side_effect = None
        args = types.SimpleNamespace(release=None)
        controller.rollback_hub(self.hub_cfg, args, transport, hub_state)
        transport.hub_install.assert_called_once_with(
            self.hub_cfg,
            "recover_pending",
            release,
            pending_release=release,
            pending_tx_id=recorded_tx_id,
        )
        self.assertFalse(hub_state.exists())

    def test_record_latest_is_monotonic_and_preserves_initial_timestamp(self):
        d = self.root / "latest-meta"
        first = bundle.record_latest(
            d, "built", "36610-" + "a" * 40, binary_version="1.8.6+zstd", binary_sha256="11" * 32, now=1000
        )
        self.assertEqual(first["build_number"], 36610)
        self.assertEqual(first["recorded_at"], 1000)

        # Older build must not overwrite newer build.
        older = bundle.record_latest(d, "built", "36600-" + "b" * 40, now=2000)
        self.assertEqual(older["build_number"], 36610)
        self.assertEqual(older["recorded_at"], 1000)

        # Same version keeps its original timestamp so drift clock does not reset.
        same = bundle.record_latest(d, "built", "36610-" + "a" * 40, now=3000)
        self.assertEqual(same["recorded_at"], 1000)

        # Newer build advances version/timestamp while preserving earlier entries in history.
        newer = bundle.record_latest(d, "built", "36620-" + "c" * 40, now=4000)
        self.assertEqual(newer["build_number"], 36620)
        self.assertEqual(newer["recorded_at"], 4000)
        newest = bundle.record_latest(d, "built", "36630-" + "d" * 40, now=5000)
        self.assertEqual(newest["build_number"], 36630)
        self.assertEqual(newest["recorded_at"], 5000)
        self.assertEqual(
            newest["history"],
            [
                {"build_number": 36610, "recorded_at": 1000},
                {"build_number": 36620, "recorded_at": 4000},
                {"build_number": 36630, "recorded_at": 5000},
            ],
        )

    def test_alert_sync_failure_on_changed_hub_and_noop_commits_and_allows_clean_retry(self):
        # 1) Changed hub: deploy commits hub state, raises AlertsSyncFailed (not rollback),
        #    and retry takes clean no-op without restarting the hub.
        install_dir, data_dir, cfg, runtime, alerts_file = self._setup_installed_hub(binary_content="hub-bin-v1")
        _, release = self._pack_linux(version="36660-" + "a" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg)
        scheduler = self._mock_scheduler()
        runtime.alerts_sync_error = RuntimeError("grafana /api/health returned 503")
        inst = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=scheduler,
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+v2",
            sleep_fn=lambda _: None,
        )
        with self.assertRaisesRegex(hub_install.AlertsSyncFailed, "grafana /api/health"):
            inst.deploy()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v2")
        saved = json.loads(inst.state_path.read_text())
        self.assertEqual(saved["version"], "36660-" + "a" * 40)
        self.assertNotIn("pending", saved)

        # Retry after fixing Grafana: skips hub restart and syncs alerts cleanly.
        runtime.events.clear()
        runtime.alerts_sync_error = None
        hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=scheduler,
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+v2",
            sleep_fn=lambda _: None,
        ).deploy()
        self.assertNotIn("stop", runtime.events)
        self.assertNotIn("start", runtime.events)
        self.assertIn("sync_alerts", runtime.events)

        # 2) Clean no-op path: alert sync failure still raises AlertsSyncFailed and retries cleanly.
        alerts_file.write_text("apiVersion: 1\nstale: true\n")
        runtime.events.clear()
        runtime.alerts_sync_error = RuntimeError("sudo install failed")
        with self.assertRaisesRegex(hub_install.AlertsSyncFailed, "sudo install failed"):
            hub_install.HubInstallation(
                release, cfg, self.fleet, runtime, scheduler=scheduler,
                run_probe=False,
                status_get_fn=lambda *_, **__: (200, "ok"),
                statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
                st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
                version_fn=lambda _: "nativelink 1.8.6+v2",
                sleep_fn=lambda _: None,
            ).deploy()
        self.assertNotIn("stop", runtime.events)
        runtime.alerts_sync_error = None
        hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=scheduler,
            run_probe=False,
            status_get_fn=lambda *_, **__: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+v2",
            sleep_fn=lambda _: None,
        ).deploy()
        self.assertNotIn("stop", runtime.events)

    def test_systemd_runtime_read_alerts_fails_closed_and_preflight_checks_grafana_sudo(self):
        runtime = hub_install.SystemdHubRuntime(self.hub_cfg)
        with patch.object(
            hub_install.subprocess,
            "run",
            return_value=subprocess.CompletedProcess(["sudo"], 1, "", "cat: /etc/grafana/x.yaml: No such file or directory\n"),
        ):
            self.assertIsNone(runtime.read_alerts("/etc/grafana/x.yaml"))
        with patch.object(
            hub_install.subprocess,
            "run",
            return_value=subprocess.CompletedProcess(["sudo"], 1, "", "sudo: a password is required\n"),
        ):
            with self.assertRaisesRegex(RuntimeError, "Failed to read Grafana alerts"):
                runtime.read_alerts("/etc/grafana/x.yaml")

        calls = []
        def fake_run(*args):
            calls.append(args)
            return ""
        with patch.object(hub_install, "run", side_effect=fake_run), patch.object(
            hub_install.subprocess,
            "run",
            return_value=subprocess.CompletedProcess(["journalctl"], 0, "{}", ""),
        ):
            runtime.preflight()
        self.assertIn(("sudo", "-n", "systemctl", "show", "grafana-server.service", "-p", "LoadState"), calls)
        self.assertIn(("sudo", "-n", "install", "--version"), calls)

    def test_systemd_preflight_requires_kernel_journal_access_when_watched(self):
        def preflight(cfg, returncode=0, stdout="{}", stderr=""):
            def journalctl(cmd, **kwargs):
                if "--dmesg" in cmd:
                    return subprocess.CompletedProcess(cmd, returncode, stdout, stderr)
                return subprocess.CompletedProcess(cmd, 0, "{}", "")

            with patch.object(hub_install, "run", return_value=""), patch.object(
                hub_install.subprocess, "run", side_effect=journalctl
            ):
                hub_install.SystemdHubRuntime(cfg).preflight()

        preflight(self.hub_cfg)
        unreadable = (
            {"returncode": 1},
            {"stderr": "Hint: You are currently not seeing messages from other users.\n"},
            {"stdout": ""},
        )
        off = dict(self.hub_cfg, health_env={"NL_HEALTH_KERNEL_JOURNAL_WATCH": 0})
        for failure in unreadable:
            with self.subTest(**failure):
                with self.assertRaisesRegex(RuntimeError, "Cannot read kernel journal"):
                    preflight(self.hub_cfg, **failure)
                preflight(off, **failure)

    def test_preflight_checks_admin_connectivity_and_workers_before_deploy(self):
        _, data_dir, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        _, release = self._pack_linux(version="36670-" + "b" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg)

        empty_scheduler = self._mock_scheduler(hosts=())
        inst = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=empty_scheduler,
            run_probe=False,
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+test",
        )
        with self.assertRaisesRegex(RuntimeError, "No workers connected"):
            inst.preflight()

        broken_scheduler = Mock()
        broken_scheduler.workers.side_effect = OSError("connection refused")
        inst_err = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=broken_scheduler,
            run_probe=False,
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+test",
        )
        with self.assertRaisesRegex(OSError, "connection refused"):
            inst_err.preflight()

    def _static_properties(self, host):
        """The platform properties a host's rendered worker config declares."""
        files = config.render(host, SOURCE)
        text = next(
            data for name, data in files.items() if name.startswith("worker") and name.endswith(".json5")
        ).decode()
        block = text.split("platform_properties: {", 1)[1].split("\n        },", 1)[0]
        values = dict(re.findall(r'^\s*"?([\w-]+)"?: \{ values: \["([^"]*)"\] \},', block, re.M))
        env = {"${NL_WORKER_NAME}": host["name"], "${NL_WORKER_SLOTS}": str(host["slots"])}
        return {key: env.get(value, value) for key, value in values.items()}

    def _spot_preflight(self, workers, installed_hub_json5=None, fleet=None):
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        if installed_hub_json5 is not None:
            (install_dir / "hub.json5").write_text(installed_hub_json5)
        release = self.root / "releases" / ("36690-" + "c" * 40)
        if not release.is_dir():
            _, release = self._pack_linux(
                version=release.name, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg
            )
        scheduler = Mock()
        scheduler.workers.return_value = [
            {"id": f"worker-{index}", "platform_properties": properties}
            for index, properties in enumerate(workers)
        ]
        inst = hub_install.HubInstallation(
            release, cfg, fleet or self.fleet, runtime, scheduler=scheduler, run_probe=False,
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+test",
        )
        return inst, runtime

    def test_every_rendered_static_worker_is_accepted_by_the_hub_spot_rules(self):
        spec = config.spot_spillover(self.hub_json5_text)
        self.assertIs(spec["enabled"], False)
        for host in self.fleet["hosts"]:
            with self.subTest(host=host["name"]):
                properties = self._static_properties(host)
                self.assertEqual(properties["worker-host"], host["name"])
                self.assertIsNone(config.spot_spillover_refusal(spec, properties))

    def test_preflight_refuses_spot_config_while_workers_lack_tier_labels(self):
        workers = [self._static_properties(host) for host in self.fleet["hosts"]]
        del workers[1]["worker_tier"], workers[1]["local_only"]
        inst, runtime = self._spot_preflight(workers)
        with self.assertRaisesRegex(
            RuntimeError, f"{workers[1]['worker-host']}: worker_tier is None.*running hub was not touched"
        ):
            inst.preflight()
        self.assertNotIn("stop", runtime.events)

    def test_first_spot_config_requires_every_static_worker_to_be_checked(self):
        workers = [self._static_properties(host) for host in self.fleet["hosts"]]
        absent = workers.pop()["worker-host"]
        # The installed hub predates the block, so an offline host is unknown.
        inst, _ = self._spot_preflight(workers, installed_hub_json5='{ schedulers: [] }')
        with self.assertRaisesRegex(RuntimeError, f"{absent}: not connected"):
            inst.preflight()
        inst, _ = self._spot_preflight(
            [*workers, self._static_properties(self.fleet["hosts"][-1])],
            installed_hub_json5='{ schedulers: [] }',
        )
        inst.preflight()
        # Once the installed hub enforces the labels, an offline host cannot
        # have registered without them and does not block later releases.
        inst, _ = self._spot_preflight(workers)
        inst.preflight()

    def test_preflight_requires_ext4_large_dir_on_the_data_filesystem(self):
        _, data_dir, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        cfg["require_ext4_large_dir"] = True
        _, release = self._pack_linux(version="36675-" + "b" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg)

        def installation(hub_cfg):
            return hub_install.HubInstallation(
                release, hub_cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
                run_probe=False,
                statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
                st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
                version_fn=lambda _: "nativelink 1.8.6+test",
            )

        # ext4 with large_dir passes.
        installation(cfg).preflight()
        self.assertEqual(runtime.data_fs_paths, [str(data_dir)])

        # ext4 without large_dir fails before any service change, naming the fix.
        runtime.events.clear()
        runtime.data_fs_info["features"] = frozenset({"has_journal", "dir_index", "extent"})
        with self.assertRaisesRegex(RuntimeError, r"sudo tune2fs -O large_dir /dev/nvme1n1p1"):
            installation(cfg).preflight()
        self.assertNotIn("stop", runtime.events)
        with self.assertRaisesRegex(RuntimeError, "large_dir"):
            installation(cfg).deploy()
        self.assertNotIn("stop", runtime.events)

        # A filesystem that is not ext4 also fails while the check is on.
        runtime.data_fs_info["fstype"] = "xfs"
        with self.assertRaisesRegex(RuntimeError, r"\(xfs\).*require_ext4_large_dir"):
            installation(cfg).preflight()

        # Turning the hub.json switch off skips the check entirely.
        runtime.data_fs_paths.clear()
        cfg_off = copy.deepcopy(cfg)
        cfg_off["require_ext4_large_dir"] = False
        installation(cfg_off).preflight()
        self.assertEqual(runtime.data_fs_paths, [])

        bad_cfg = copy.deepcopy(cfg)
        bad_cfg["require_ext4_large_dir"] = "yes"
        with self.assertRaisesRegex(ValueError, "require_ext4_large_dir"):
            config.hub_config(bad_cfg)

    def test_data_fs_reads_device_and_ext4_features(self):
        tune2fs = (
            "tune2fs 1.47.0 (5-Feb-2023)\n"
            "Filesystem volume name:   <none>\n"
            "Filesystem features:      has_journal ext_attr resize_inode dir_index filetype "
            "needs_recovery extent 64bit flex_bg large_dir sparse_super large_file huge_file "
            "dir_nlink extra_isize metadata_csum\n"
            "Filesystem flags:         signed_directory_hash\n"
        )
        calls = []

        def fake_run(cmd):
            calls.append(cmd)
            return "/dev/nvme1n1p1 ext4\n" if cmd[0] == "findmnt" else tune2fs

        with patch.object(data_fs, "_run", side_effect=fake_run):
            info = data_fs.read("/mnt/cache/nativelink", sudo=True)
        self.assertEqual(calls[0][-2:], ["--target", "/mnt/cache/nativelink"])
        self.assertEqual(calls[1], ["sudo", "-n", "tune2fs", "-l", "/dev/nvme1n1p1"])
        self.assertEqual((info["source"], info["fstype"]), ("/dev/nvme1n1p1", "ext4"))
        self.assertIn("large_dir", info["features"])
        data_fs.check_large_dir(info)

        # A non-ext4 filesystem is described without running tune2fs.
        calls.clear()
        with patch.object(data_fs, "_run", side_effect=lambda cmd: calls.append(cmd) or "tmpfs tmpfs\n"):
            info = data_fs.read("/tmp/x", sudo=False)
        self.assertEqual(len(calls), 1)
        self.assertIsNone(info["features"])

        with self.assertRaisesRegex(RuntimeError, "Filesystem features"):
            data_fs.parse_tune2fs_features("tune2fs 1.47.0\n")

    def test_noop_requires_live_proc_observations_and_exact_nl_env(self):
        _, data_dir, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-same")
        _, release = self._pack_linux(version="36680-" + "c" * 40, hub_bin_content="hub-bin-same", hub_cfg_override=cfg)
        cand_dir = release / "hub"
        inst = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
            run_probe=False,
            version_fn=lambda _: "nativelink 1.8.6+test",
        )

        # Missing /proc/<pid>/exe observation must NOT take the no-op path.
        with patch.object(runtime, "running_binary_digest", return_value=None):
            self.assertFalse(inst._core_already_running_candidate(cand_dir, []))

        # Missing /proc/<pid>/environ observation must NOT take the no-op path.
        with patch.object(runtime, "running_env", return_value=None):
            self.assertFalse(inst._core_already_running_candidate(cand_dir, []))

        # Extra stale NL_* variable in live env must NOT take the no-op path.
        stale_env = dict(runtime.running_env(), NL_HUB_CAS_MAX_BYTES="999")
        with patch.object(runtime, "running_env", return_value=stale_env):
            self.assertFalse(inst._core_already_running_candidate(cand_dir, []))

        # Unit-owned NL_LOG=json is allowed and matches the clean no-op path.
        unit_env = dict(runtime.running_env(), NL_LOG="json", PATH="/usr/bin")
        with patch.object(runtime, "running_env", return_value=unit_env):
            self.assertTrue(inst._core_already_running_candidate(cand_dir, []))

    def test_preflight_fails_closed_on_unmanaged_hub_env_keys_and_renders_health_env(self):
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        # Legacy NL_HUB_CAS_MAX_BYTES is allowed to be retired, while unmanaged
        # health keys like NL_HEALTH_ALERT_CMD or NL_HEALTH_MAX_* must fail closed.
        base_env = (install_dir / "hub.env").read_text()
        (install_dir / "hub.env").write_text(
            base_env
            + "NL_HUB_CAS_MAX_BYTES=3734977866444\n"
            + "NL_HEALTH_ALERT_CMD=/usr/local/bin/alert-hub\n"
            + "NL_HEALTH_MAX_FORCED_EVICTIONS=5\n"
        )
        _, release = self._pack_linux(version="36690-" + "d" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg)
        inst = hub_install.HubInstallation(
            release, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
            run_probe=False,
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+test",
        )
        with self.assertRaisesRegex(
            RuntimeError,
            r"NL_HEALTH_ALERT_CMD.*NL_HEALTH_MAX_FORCED_EVICTIONS",
        ):
            inst.preflight()

        # Declaring those keys under hub.json health_env renders them into hub.env
        # and lets preflight pass (while still retiring NL_HUB_CAS_MAX_BYTES).
        cfg_with_health = copy.deepcopy(cfg)
        cfg_with_health["health_env"] = {
            "NL_HEALTH_ALERT_CMD": "/usr/local/bin/alert-hub",
            "NL_HEALTH_MAX_FORCED_EVICTIONS": 5,
        }
        _, release_health = self._pack_linux(
            version="36691-" + "e" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg_with_health
        )
        rendered_env = config.parse_hub_env((release_health / "hub/hub.env").read_text())
        self.assertEqual(rendered_env["NL_HEALTH_ALERT_CMD"], "/usr/local/bin/alert-hub")
        self.assertEqual(rendered_env["NL_HEALTH_MAX_FORCED_EVICTIONS"], "5")
        inst_ok = hub_install.HubInstallation(
            release_health, cfg_with_health, self.fleet, runtime, scheduler=self._mock_scheduler(),
            run_probe=False,
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+test",
        )
        inst_ok.preflight()

        # Non-NL_HEALTH_* keys or NL_HEALTH_EXPECTED_WORKERS in health_env are rejected.
        bad_cfg = copy.deepcopy(cfg)
        bad_cfg["health_env"] = {"NL_HUB_DATA": "/tmp/other"}
        with self.assertRaisesRegex(ValueError, "Invalid hub health_env key"):
            config.hub_config(bad_cfg)
        bad_cfg2 = copy.deepcopy(cfg)
        bad_cfg2["health_env"] = {"NL_HEALTH_EXPECTED_WORKERS": 99}
        with self.assertRaisesRegex(ValueError, "Invalid hub health_env key"):
            config.hub_config(bad_cfg2)

    def test_failed_noop_rerun_recovery_does_not_rollback_healthy_hub(self):
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v0")
        _, release_v1 = self._pack_linux(version="36700-" + "1" * 40, hub_bin_content="hub-bin-v1", hub_cfg_override=cfg)
        inst_v1 = hub_install.HubInstallation(
            release_v1, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
            tx_id="tx-v1",
            watch_seconds=0,
            run_probe=False,
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+v1",
            status_get_fn=lambda _url, timeout=10: (200, "ok"),
        )
        inst_v1.deploy()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v1")
        state_after_v1 = json.loads((install_dir / "hub-release-state.json").read_text())
        self.assertEqual(state_after_v1["tx_id"], "tx-v1")
        self.assertIsNotNone(state_after_v1["previous"])

        # Re-running deploy for the same committed release with a new tx_id takes
        # the no-op path; simulate a failure during verification before state save.
        runtime.events.clear()
        inst_rerun = hub_install.HubInstallation(
            release_v1, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
            tx_id="tx-rerun",
            watch_seconds=0,
            run_probe=False,
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+v1",
            status_get_fn=lambda _url, timeout=10: (503, "transient"),
            status_timeout_seconds=0.0,
            sleep_fn=lambda _s: None,
        )
        with self.assertRaises(RuntimeError):
            inst_rerun.deploy()

        # Recovering the failed no-op fence must NOT roll back the healthy v1 hub to v0.
        runtime.events.clear()
        inst_recover = hub_install.HubInstallation(
            release_v1, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
            pending_release=release_v1,
            pending_tx_id="tx-rerun",
            run_probe=False,
            version_fn=lambda _: "nativelink 1.8.6+v1",
            status_get_fn=lambda _url, timeout=10: (200, "ok"),
        )
        inst_recover.recover_pending()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v1")
        self.assertNotIn("stop", runtime.events)

        # In contrast, recovering a fence whose tx_id matches the committed deploy
        # (e.g. SSH dropped right after commit) DOES roll back to v0.
        inst_recover_committed = hub_install.HubInstallation(
            release_v1, cfg, self.fleet, runtime, scheduler=self._mock_scheduler(),
            pending_release=release_v1,
            pending_tx_id="tx-v1",
            run_probe=False,
            version_fn=lambda _: "nativelink 1.8.6+v0",
            status_get_fn=lambda _url, timeout=10: (200, "ok"),
        )
        inst_recover_committed.recover_pending()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v0")
        self.assertIn("stop", runtime.events)

    def test_worker_rollout_continues_when_hub_metadata_recording_fails(self):
        transport = Mock()
        transport.record_latest.side_effect = subprocess.CalledProcessError(255, ["ssh"])
        stderr = io.StringIO()
        with patch.object(controller, "_load_hub_cfg", return_value={"host": "headcrash"}):
            with contextlib.redirect_stderr(stderr):
                controller._record_latest_best_effort(
                    transport, "36710-" + "a" * 40, Path("/tmp/bundle.py"), source="workers"
                )
        self.assertIn("WARNING: failed to record latest approved release metadata", stderr.getvalue())

        stderr_cfg = io.StringIO()
        with patch.object(controller, "_load_hub_cfg", side_effect=ValueError("bad hub.json")):
            with contextlib.redirect_stderr(stderr_cfg):
                controller._record_latest_best_effort(
                    transport, "36710-" + "a" * 40, Path("/tmp/bundle.py"), source="workers"
                )
        self.assertIn("bad hub.json", stderr_cfg.getvalue())

    def test_record_release_does_not_contend_with_fleet_lock(self):
        version = "36720-" + "f" * 40
        archive, _ = self._pack_linux(version=version, hub_bin_content="hub-bin-v1")
        artifacts_dir = self.root / version
        artifacts_dir.mkdir()
        (artifacts_dir / "linux-x86_64.tar.gz").write_bytes(archive.read_bytes())
        (artifacts_dir / "linux-x86_64.tar.gz.sha256").write_bytes(
            archive.with_suffix(".gz.sha256").read_bytes()
        )
        state_dir = self.root / "controller-state"
        state_dir.mkdir()
        transport = Mock()
        with (state_dir / "fleet.lock").open("a") as held_lock:
            fcntl.flock(held_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with (
                patch.object(controller, "controller_state_dir", return_value=state_dir),
                patch.object(controller, "_load_hub_cfg", return_value=self.hub_cfg),
                patch.object(controller, "Transport", return_value=transport),
            ):
                controller.main([
                    "record-release",
                    "--artifacts", str(artifacts_dir),
                    "--identity", str(self.root / "id"),
                    "--known-hosts", str(self.root / "kh"),
                ])
        transport.sync_worker_alerts.assert_called_once()
        transport.record_latest.assert_called_once()
        self.assertEqual(transport.record_latest.call_args.args[1], "built")
        self.assertEqual(transport.record_latest.call_args.args[2], version)

    def test_pipeline_has_independent_hub_approval_and_deploy_steps(self):
        yml = (REPO / ".buildkite/pipeline-nativelink-release.yml").read_text()
        deps_by_key = {}
        current_key = None
        in_depends_on = False
        for raw in yml.splitlines():
            stripped = raw.strip()
            if not stripped or stripped.startswith("#"):
                continue
            if raw.startswith("  - "):
                current_key = None
                in_depends_on = False
            if stripped.startswith("key:"):
                current_key = stripped.split(":", 1)[1].strip().strip('"')
                deps_by_key.setdefault(current_key, set())
                in_depends_on = False
            elif stripped == "depends_on:":
                in_depends_on = True
            elif in_depends_on and stripped.startswith("- "):
                if current_key is not None:
                    deps_by_key[current_key].add(stripped[2:].strip().strip('"'))
            elif not raw.startswith("      "):
                in_depends_on = False

        def transitive_deps(step_key):
            seen = set()
            stack = list(deps_by_key[step_key])
            while stack:
                item = stack.pop()
                if item not in seen:
                    seen.add(item)
                    stack.extend(deps_by_key.get(item, ()))
            return seen

        worker_deps = transitive_deps("nativelink-deploy")
        hub_deps = transitive_deps("nativelink-hub-deploy")
        record_deps = transitive_deps("nativelink-record-release")

        # Worker deploy must not depend on hub approval/deploy.
        self.assertNotIn("nativelink-approve", worker_deps)
        self.assertIn("nativelink-build-linux", worker_deps)
        self.assertIn("nativelink-build-darwin", worker_deps)
        self.assertIn("nativelink-record-release", worker_deps)
        self.assertNotIn("nativelink-hub-approve", worker_deps)
        self.assertNotIn("nativelink-hub-deploy", worker_deps)

        # Hub deploy must not depend on worker approval/deploy or darwin build.
        self.assertIn("nativelink-hub-approve", hub_deps)
        self.assertIn("nativelink-build-linux", hub_deps)
        self.assertNotIn("nativelink-approve", hub_deps)
        self.assertNotIn("nativelink-deploy", hub_deps)
        self.assertNotIn("nativelink-build-darwin", hub_deps)

        # Release metadata recording runs automatically after Linux build without waiting for approvals.
        self.assertIn("nativelink-build-linux", record_deps)
        self.assertNotIn("nativelink-approve", record_deps)
        self.assertNotIn("nativelink-hub-approve", record_deps)

        # Non-main builds cannot invoke deploy-hub or record-release.
        script = REPO / ".buildkite/steps/nativelink-release.sh"
        for subcmd in ("deploy-hub", "record-release"):
            result = subprocess.run(
                ["bash", str(script), subcmd],
                capture_output=True,
                env={**os.environ, "BUILDKITE": "true", "BUILDKITE_BRANCH": "feature"},
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(b"require a main-branch", result.stderr)

    # --- Hub start-up time, stop-during-startup and leftover pending fences -------------

    def _hub_inst(self, release, cfg, runtime, clock, status_get, **overrides):
        data_dir = Path(cfg["data_dir"])
        kwargs = dict(
            scheduler=self._mock_scheduler(),
            run_probe=False,
            status_get_fn=status_get,
            statvfs_fn=lambda _: _fake_statvfs(3_936_818_806_784, 5_000_000_000),
            st_dev_fn=lambda p: 1 if str(p).startswith(str(data_dir)) else 2,
            version_fn=lambda _: "nativelink 1.8.6+test",
            sleep_fn=clock.sleep,
            monotonic_fn=clock.monotonic,
        )
        kwargs.update(overrides)
        return hub_install.HubInstallation(release, cfg, self.fleet, runtime, **kwargs)

    @staticmethod
    def _startup_status(clock, runtime, ready_after):
        """A /status that answers 200 `ready_after[n]` seconds after the nth start.

        None means that start never becomes ready. Before any start the hub that is
        already running is ready.
        """
        starts = []
        runtime.start_hook = lambda _pid: starts.append(clock.now)

        def get(_url, timeout=10):
            if not starts:
                return 200, "ok"
            delay = ready_after[min(len(starts), len(ready_after)) - 1]
            if delay is not None and clock.now - starts[-1] >= delay:
                return 200, "ok"
            return 0, "<urlopen error [Errno 111] Connection refused>"

        return get

    def test_deploy_waits_for_a_hub_that_takes_longer_than_a_minute_to_become_ready(self):
        install_dir, data_dir, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        _, release = self._pack_linux(
            version="36800-" + "a" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg
        )
        clock = _FakeClock()
        status = self._startup_status(clock, runtime, [66])
        inst = self._hub_inst(release, cfg, runtime, clock, status)
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            inst.deploy()
        out = stdout.getvalue()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v2")
        self.assertEqual(runtime.events.count("stop"), 1)
        self.assertEqual(runtime.events.count("start"), 1)
        self.assertIn("still starting after 30s", out)
        self.assertIn("Hub /status returned 200 after 66s", out)
        saved = json.loads(inst.state_path.read_text())
        self.assertEqual(saved["version"], "36800-" + "a" * 40)
        self.assertNotIn("pending", saved)

    def test_old_fixed_sixty_second_ceiling_rolled_back_the_same_slow_hub(self):
        _, _, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        _, release = self._pack_linux(
            version="36801-" + "a" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg
        )
        clock = _FakeClock()
        status = self._startup_status(clock, runtime, [66, 5])
        inst = self._hub_inst(release, cfg, runtime, clock, status, status_timeout_seconds=60.0)
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaisesRegex(install.RestoredAfterFailure, "within 60.0s"):
                inst.deploy()

    def test_never_ready_candidate_is_rolled_back_with_a_rollback_wait_that_fits_a_slow_start(self):
        install_dir, _, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        old_env = (install_dir / "hub.env").read_text()
        _, release = self._pack_linux(
            version="36802-" + "a" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg
        )
        clock = _FakeClock()
        # The candidate never listens; the restored hub needs 62 s, as measured.
        status = self._startup_status(clock, runtime, [None, 62])
        inst = self._hub_inst(release, cfg, runtime, clock, status)
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr), contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(
                install.RestoredAfterFailure, f"within {hub_install.HUB_STATUS_TIMEOUT_SECONDS}s"
            ):
                inst.deploy()
        self.assertIn("rolling back automatically", stderr.getvalue())
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v1")
        self.assertEqual((install_dir / "hub.env").read_text(), old_env)
        self.assertEqual(
            [e for e in runtime.events if e in ("stop", "start")], ["stop", "start", "stop", "start"]
        )
        self.assertGreaterEqual(clock.now, hub_install.HUB_STATUS_TIMEOUT_SECONDS + 62)
        saved = json.loads(inst.state_path.read_text())
        self.assertNotIn("pending", saved)
        self.assertNotIn("pending_release", saved)

    def test_rollback_wait_has_its_own_ceiling(self):
        _, _, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        _, release = self._pack_linux(
            version="36803-" + "a" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg
        )
        clock = _FakeClock()
        status = self._startup_status(clock, runtime, [None, 62])
        inst = self._hub_inst(
            release, cfg, runtime, clock, status,
            status_timeout_seconds=30.0, recover_status_timeout_seconds=300.0,
        )
        with contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(install.RestoredAfterFailure, "within 30.0s"):
                inst.deploy()
        # The candidate gave up after 30 s; the rollback still waited out the 62 s start.
        self.assertGreaterEqual(clock.now, 30 + 62)

    def test_leftover_pending_fence_is_settled_in_the_next_deploy_without_an_extra_restart(self):
        install_dir, _, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        hub_state = self.root / "hub-pending.json"
        _, release1 = self._pack_linux(
            version="38198-" + "a" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg
        )
        _, release2 = self._pack_linux(
            version="38199-" + "b" * 40, hub_bin_content="hub-bin-v3", hub_cfg_override=cfg
        )
        clock = _FakeClock()
        # Both the candidate and the restored hub need more than the old 60 s.
        status = self._startup_status(clock, runtime, [66, 62])

        def transport_for(**overrides):
            def make(release, pending_release, tx_id, pending_tx_id):
                return self._hub_inst(
                    release, cfg, runtime, clock, status,
                    pending_release=pending_release, tx_id=tx_id,
                    pending_tx_id=pending_tx_id, **overrides,
                )

            return _InProcessHubTransport(make)

        # First window: the installer of the failed rollout (60 s ceilings) cannot
        # confirm its own rollback, so the fence stays behind.
        with contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(subprocess.CalledProcessError):
                controller.rollout_hub(
                    cfg, release1, transport_for(status_timeout_seconds=60.0), hub_state
                )
        self.assertTrue(hub_state.exists())
        left_behind = json.loads((install_dir / "hub-release-state.json").read_text())
        self.assertIn("pending", left_behind)
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v1")
        # The restored hub finishes starting and serves.
        clock.now += 600

        # Next approved window, with the real timeouts: one deploy settles and deploys.
        runtime.events.clear()
        status = self._startup_status(clock, runtime, [66])
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(io.StringIO()):
            controller.rollout_hub(cfg, release2, transport_for(), hub_state)
        self.assertIn("Settled the interrupted hub transaction without restarting", stdout.getvalue())
        self.assertFalse(hub_state.exists())
        self.assertEqual(
            [e for e in runtime.events if e in ("stop", "start")], ["stop", "start"],
            "settling the stale fence must not restart the hub; only the deploy does",
        )
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v3")
        saved = json.loads((install_dir / "hub-release-state.json").read_text())
        self.assertNotIn("pending", saved)
        self.assertNotIn("pending_release", saved)
        self.assertEqual(saved["version"], "38199-" + "b" * 40)
        self.assertIn(str(release1), saved["owned_releases"])

    def _leave_pending_fence(self):
        install_dir, _, cfg, runtime, _ = self._setup_installed_hub(binary_content="hub-bin-v1")
        _, release = self._pack_linux(
            version="36810-" + "a" * 40, hub_bin_content="hub-bin-v2", hub_cfg_override=cfg
        )
        clock = _FakeClock()
        inst = self._hub_inst(release, cfg, runtime, clock, lambda *_a, **_k: (200, "ok"))
        snapshot = inst.snapshot()
        state = {"version": "imported", "pending": snapshot, "pending_release": str(release)}
        install.save(inst.state_path, state)
        return install_dir, cfg, runtime, release, clock

    def test_settle_pending_and_rollback_hub_do_not_restart_a_hub_already_on_the_snapshot(self):
        for command in ("settle_pending", "recover_pending", "rollback"):
            with self.subTest(command=command):
                self.setUp()
                install_dir, cfg, runtime, release, clock = self._leave_pending_fence()
                runtime.events.clear()
                inst = self._hub_inst(release, cfg, runtime, clock, lambda *_a, **_k: (200, "ok"))
                with contextlib.redirect_stdout(io.StringIO()):
                    getattr(inst, command)()
                self.assertNotIn("stop", runtime.events)
                self.assertNotIn("start", runtime.events)
                saved = json.loads(inst.state_path.read_text())
                self.assertNotIn("pending", saved)
                self.assertNotIn("pending_release", saved)
                self.assertIn(str(release), saved["owned_releases"])
                self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v1")

    def test_no_restart_rollback_restarts_an_inactive_slots_exporter(self):
        install_dir, cfg, runtime, release, clock = self._leave_pending_fence()
        runtime.exporter_up = False
        runtime.events.clear()
        inst = self._hub_inst(release, cfg, runtime, clock, lambda *_a, **_k: (200, "ok"))
        with contextlib.redirect_stdout(io.StringIO()):
            inst.rollback()
        self.assertNotIn("stop", runtime.events)
        self.assertNotIn("start", runtime.events)
        self.assertEqual([e for e in runtime.events if e == "restart_exporter"], ["restart_exporter"])
        self.assertTrue(runtime.exporter_up)
        self.assertNotIn("pending", json.loads(inst.state_path.read_text()))
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v1")

    def test_settle_pending_refuses_unless_the_running_hub_is_the_recorded_installation(self):
        cases = {
            "running binary differs": lambda d, rt: setattr(rt, "running_sha", "0" * 64),
            "installed file differs": lambda d, rt: (d / "nativelink").write_text("partial-write"),
            "hub stopped": lambda d, rt: setattr(rt, "active", False),
            "running env differs": lambda d, rt: setattr(rt, "running_env_map", {"NL_HUB_DATA": "/x"}),
        }
        for label, break_it in cases.items():
            with self.subTest(case=label):
                self.setUp()
                install_dir, cfg, runtime, release, clock = self._leave_pending_fence()
                break_it(install_dir, runtime)
                runtime.events.clear()
                inst = self._hub_inst(release, cfg, runtime, clock, lambda *_a, **_k: (200, "ok"))
                with self.assertRaisesRegex(RuntimeError, "run rollback-hub before deploying"):
                    inst.settle_pending()
                self.assertEqual(runtime.events, [])
                self.assertIn("pending", json.loads(inst.state_path.read_text()))

        with self.subTest(case="status not 200"):
            self.setUp()
            install_dir, cfg, runtime, release, clock = self._leave_pending_fence()
            inst = self._hub_inst(release, cfg, runtime, clock, lambda *_a, **_k: (503, "starting"))
            with contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaisesRegex(RuntimeError, "run rollback-hub before deploying"):
                    inst.settle_pending()
            self.assertEqual(runtime.events, [])

    def test_rollback_hub_still_restarts_when_the_running_hub_is_not_the_snapshot(self):
        install_dir, cfg, runtime, release, clock = self._leave_pending_fence()
        (install_dir / "nativelink").write_text("partial-write")
        runtime.events.clear()
        status = self._startup_status(clock, runtime, [66])
        inst = self._hub_inst(release, cfg, runtime, clock, status)
        with contextlib.redirect_stdout(io.StringIO()):
            inst.recover_pending()
        self.assertEqual((install_dir / "nativelink").read_text(), "hub-bin-v1")
        self.assertEqual([e for e in runtime.events if e in ("stop", "start")], ["stop", "start"])
        self.assertNotIn("pending", json.loads(inst.state_path.read_text()))

    def test_controller_refuses_a_leftover_fence_that_cannot_be_settled_without_restart(self):
        hub_state = self.root / "hub-pending.json"
        hub_state.write_text(json.dumps({"host": "headcrash", "release": "/r/1", "tx_id": "t"}))
        release = Path(self.hub_cfg["install_dir"]) / ("releases/36820-" + "a" * 40)
        transport = Mock()
        transport.hub_install.side_effect = subprocess.CalledProcessError(1, "ssh")
        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(RuntimeError, "run rollback-hub first"):
                controller.rollout_hub(self.hub_cfg, release, transport, hub_state)
        self.assertTrue(hub_state.exists())
        transport.hub_install.assert_called_once_with(
            self.hub_cfg, "settle_pending", release, pending_release=Path("/r/1")
        )

    def test_deploy_hub_cli_reaches_rollout_with_leftover_pending_fence(self):
        version = "38200-" + "c" * 40
        archive, _ = self._pack_linux(version=version, hub_bin_content="hub-bin-v2")
        artifacts_dir = self.root / version
        artifacts_dir.mkdir()
        (artifacts_dir / "linux-x86_64.tar.gz").write_bytes(archive.read_bytes())
        (artifacts_dir / "linux-x86_64.tar.gz.sha256").write_bytes(
            archive.with_suffix(".gz.sha256").read_bytes()
        )
        state_dir = self.root / "controller-state"
        state_dir.mkdir()
        hub_state = state_dir / "hub-pending.json"
        hub_state.write_text(json.dumps({"host": "headcrash", "release": "/r/old", "tx_id": "t"}))
        transport = Mock()
        staged = Path("/staged/release")
        transport.stage_hub.return_value = staged
        seen = {}

        def capture_rollout(hub_cfg, release, transport_arg, hub_state_path, **kwargs):
            seen["hub_cfg"] = hub_cfg
            seen["release"] = release
            seen["hub_state_path"] = hub_state_path
            seen["fence_exists"] = hub_state_path.exists()
            seen["kwargs"] = kwargs

        with (
            patch.object(controller, "controller_state_dir", return_value=state_dir),
            patch.object(controller, "_load_hub_cfg", return_value=self.hub_cfg),
            patch.object(controller, "Transport", return_value=transport),
            patch.object(controller, "rollout_hub", side_effect=capture_rollout) as rollout,
        ):
            controller.main([
                "deploy-hub",
                "--artifacts", str(artifacts_dir),
                "--identity", str(self.root / "id"),
                "--known-hosts", str(self.root / "kh"),
            ])
        rollout.assert_called_once()
        self.assertTrue(seen["fence_exists"])
        self.assertEqual(seen["hub_state_path"], hub_state)
        self.assertEqual(seen["release"], staged)
        self.assertEqual(seen["kwargs"].get("worker_state_path"), state_dir / "pending.json")
        transport.stage_hub.assert_called_once()
        transport.record_latest.assert_called_once()

    def _fake_systemd(self, ignore_sigterm):
        """Put a fake sudo/systemctl on PATH that runs a real hub process."""
        state = self.root / "fake-systemd"
        state.mkdir()
        bindir = state / "bin"
        bindir.mkdir()
        (state / "hub.py").write_text(
            "import os, signal, time\n"
            "if os.environ.get('HUB_IGNORE_SIGTERM') == '1':\n"
            "    signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
            "open(os.path.join(os.environ['FAKE_HUB_DIR'], 'ready'), 'w').close()\n"
            "time.sleep(600)\n"
        )
        (bindir / "sudo").write_text('#!/bin/sh\nshift\nexec "$@"\n')
        (bindir / "systemctl").write_text(
            f"#!{sys.executable}\n"
            "import os, signal, subprocess, sys, time\n"
            "state = os.environ['FAKE_HUB_DIR']\n"
            "pidfile = os.path.join(state, 'pid')\n"
            "def pid():\n"
            "    try:\n"
            "        return int(open(pidfile).read())\n"
            "    except (OSError, ValueError):\n"
            "        return 0\n"
            "def alive():\n"
            "    p = pid()\n"
            "    if p <= 0:\n"
            "        return False\n"
            "    try:\n"
            "        os.kill(p, 0)\n"
            "    except OSError:\n"
            "        return False\n"
            "    try:\n"
            "        ps = subprocess.run(['ps', '-o', 'stat=', '-p', str(p)],\n"
            "                            capture_output=True, text=True)\n"
            "    except OSError:\n"
            "        return True\n"
            "    return not (ps.returncode == 0 and ps.stdout.strip().startswith('Z'))\n"
            "args = sys.argv[1:]\n"
            "if args[0] == 'start':\n"
            "    child = subprocess.Popen([sys.executable, os.path.join(state, 'hub.py')],\n"
            "                             start_new_session=True,\n"
            "                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n"
            "    open(pidfile, 'w').write(str(child.pid))\n"
            "    ready = os.path.join(state, 'ready')\n"
            "    deadline = time.time() + 10\n"
            "    while time.time() < deadline:\n"
            "        if os.path.isfile(ready):\n"
            "            break\n"
            "        if child.poll() is not None:\n"
            "            sys.exit(1)\n"
            "        time.sleep(0.05)\n"
            "    else:\n"
            "        sys.exit(1)\n"
            "elif args[0] == 'stop':\n"
            "    if alive():\n"
            "        os.kill(pid(), signal.SIGTERM)\n"
            "elif args[0] == 'kill':\n"
            "    if alive():\n"
            "        os.kill(pid(), signal.SIGKILL)\n"
            "        for _ in range(100):\n"
            "            if not alive():\n"
            "                break\n"
            "            time.sleep(0.05)\n"
            "elif args[0] == 'is-active':\n"
            "    sys.exit(0 if alive() else 3)\n"
            "elif args[0] == 'show':\n"
            "    prop = args[args.index('-p') + 1]\n"
            "    if prop == 'MainPID':\n"
            "        print(pid() if alive() else 0)\n"
            "    else:\n"
            "        print('active' if alive() else 'inactive')\n"
        )
        for script in bindir.iterdir():
            script.chmod(0o755)
        env = {
            "PATH": f"{bindir}{os.pathsep}{os.environ['PATH']}",
            "FAKE_HUB_DIR": str(state),
            "HUB_IGNORE_SIGTERM": "1" if ignore_sigterm else "0",
        }
        patcher = patch.dict(os.environ, env)
        patcher.start()
        self.addCleanup(patcher.stop)

        def reap():
            try:
                os.kill(int((state / "pid").read_text()), 9)
            except (OSError, ValueError):
                pass

        self.addCleanup(reap)
        return state

    @staticmethod
    def _process_gone(pid, seconds=5.0):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            try:
                os.kill(pid, 0)
            except OSError:
                return True
            try:
                ps = subprocess.run(
                    ["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True
                )
            except OSError:
                ps = None
            if ps is not None and ps.returncode == 0 and ps.stdout.strip().startswith("Z"):
                return True
            time.sleep(0.05)
        return False

    def test_stopping_a_hub_that_ignores_sigterm_during_startup_escalates_promptly(self):
        self._fake_systemd(ignore_sigterm=True)
        runtime = hub_install.SystemdHubRuntime(
            self.hub_cfg, stop_grace_seconds=1.0, kill_wait_seconds=10.0
        )
        pid = runtime.start()
        self.assertTrue(runtime.is_active())
        stderr = io.StringIO()
        started = time.monotonic()
        with contextlib.redirect_stderr(stderr):
            runtime.stop()
        elapsed = time.monotonic() - started
        self.assertFalse(runtime.is_active())
        self.assertEqual(runtime.main_pid(), 0)
        self.assertLess(elapsed, 10.0, "must not wait out the unit's 90 s stop timeout")
        self.assertIn("sending SIGKILL", stderr.getvalue())
        self.assertTrue(self._process_gone(pid))

    def test_stopping_a_hub_that_honours_sigterm_does_not_escalate(self):
        self._fake_systemd(ignore_sigterm=False)
        runtime = hub_install.SystemdHubRuntime(
            self.hub_cfg, stop_grace_seconds=10.0, kill_wait_seconds=10.0
        )
        pid = runtime.start()
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            runtime.stop()
        self.assertFalse(runtime.is_active())
        self.assertNotIn("SIGKILL", stderr.getvalue())
        self.assertTrue(self._process_gone(pid))

    def test_stop_reports_a_unit_that_survives_sigkill(self):
        clock = _FakeClock()
        runtime = hub_install.SystemdHubRuntime(
            self.hub_cfg, stop_grace_seconds=2.0, kill_wait_seconds=3.0,
            sleep_fn=clock.sleep, monotonic_fn=clock.monotonic,
        )
        with patch.object(hub_install, "run", return_value=""), patch.object(
            hub_install.subprocess, "run",
            return_value=subprocess.CompletedProcess([], 0, "deactivating\n", ""),
        ):
            with contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaisesRegex(RuntimeError, "still active after stop and SIGKILL"):
                    runtime.stop()
        self.assertGreaterEqual(clock.now, 5.0)

    def test_stop_returns_if_the_unit_exits_after_the_grace_wait(self):
        runtime = hub_install.SystemdHubRuntime(
            self.hub_cfg, stop_grace_seconds=2.0, kill_wait_seconds=3.0
        )
        calls = []

        def fake_run(*args):
            calls.append(args)
            return ""

        with patch.object(hub_install, "run", side_effect=fake_run), patch.object(
            runtime, "_wait_stopped", return_value=False
        ), patch.object(runtime, "active_state", return_value="inactive"):
            runtime.stop()
        self.assertEqual(
            calls,
            [("sudo", "-n", "systemctl", "stop", "--no-block", runtime.service)],
        )

    def test_stop_tolerates_systemctl_kill_failing_on_an_inactive_unit(self):
        runtime = hub_install.SystemdHubRuntime(
            self.hub_cfg, stop_grace_seconds=2.0, kill_wait_seconds=3.0
        )
        states = iter(["deactivating", "inactive"])

        def fake_run(*args):
            if "kill" in args:
                raise RuntimeError("systemctl kill failed (exit 1): Unit not found")
            return ""

        with patch.object(hub_install, "run", side_effect=fake_run), patch.object(
            runtime, "_wait_stopped", return_value=False
        ), patch.object(runtime, "active_state", side_effect=lambda: next(states)):
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                runtime.stop()
        self.assertIn("sending SIGKILL", stderr.getvalue())

    def test_stop_reraises_systemctl_kill_failure_if_the_unit_is_still_active(self):
        runtime = hub_install.SystemdHubRuntime(
            self.hub_cfg, stop_grace_seconds=2.0, kill_wait_seconds=3.0
        )
        states = iter(["deactivating", "active"])

        def fake_run(*args):
            if "kill" in args:
                raise RuntimeError("systemctl kill failed (exit 1): Access denied")
            return ""

        with patch.object(hub_install, "run", side_effect=fake_run), patch.object(
            runtime, "_wait_stopped", return_value=False
        ), patch.object(runtime, "active_state", side_effect=lambda: next(states)):
            with contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaisesRegex(RuntimeError, "Access denied"):
                    runtime.stop()


class _FakeClock:
    def __init__(self):
        self.now = 0.0

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


class _InProcessHubTransport:
    """Runs installer commands in-process with the exit semantics of hub_install.main."""

    def __init__(self, make_installation):
        self._make = make_installation

    def hub_install(self, hub_cfg, command, release, pending_release=None,
                    watch_seconds=None, tx_id=None, pending_tx_id=None):
        installation = self._make(release, pending_release, tx_id, pending_tx_id)
        try:
            getattr(installation, command)()
        except install.RestoredAfterFailure as error:
            raise controller.DeployRestoredError(str(error)) from error
        except RuntimeError as error:
            raise subprocess.CalledProcessError(1, command) from error
