"""Exercise real files and transaction control with isolated service/scheduler adapters."""

import copy
import io
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch

REPO = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
SOURCE = REPO / "tools/remote-execution/nativelink"
sys.path.insert(0, str(SOURCE / "release"))
import bundle
import config
import controller
import health
import install


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.fleet = config.inventory(SOURCE / "release/hosts.json")

    def package(self):
        binaries = self.root / "bin"
        binaries.mkdir()
        for name in ("nativelink", "release-probe", "LICENSE"):
            (binaries / name).write_text("candidate")
        output = self.root / "artifacts"
        bundle.pack(REPO, binaries, output, "123-" + "a" * 40, "darwin-arm64")
        archive = output / "darwin-arm64.tar.gz"
        release = self.root / "release"
        bundle.unpack(archive, bundle.digest(archive), release)
        return archive, release

    def test_all_twelve_hosts_preserve_capacity_and_paths(self):
        self.assertEqual(len(self.fleet["hosts"]), 12)
        self.assertEqual(sum(h["slots"] for h in self.fleet["hosts"]), 159)
        for host in self.fleet["hosts"]:
            files = config.render(host, SOURCE)
            cfg = files.get("worker.json5", files.get("worker-macos.json5"))
            self.assertEqual(config.capacity(host, cfg, files["service"]),
                             (host["slots"], host["store_cap"], host["data"]))
        zakalwe = next(h for h in self.fleet["hosts"] if h["name"] == "zakalwe")
        self.assertEqual(zakalwe["store_cap"], 25000000000)
        self.assertEqual(zakalwe["data"], "/Users/brianduff/nativelink-data/v1.8")

    def test_artifacts_verify_roundtrip_and_idempotent_stage(self):
        archive, release = self.package()
        bundle.unpack(archive, bundle.digest(archive), release)
        self.assertEqual(bundle.verify(release)["version"], "123-" + "a" * 40)
        (release / "nativelink").write_text("tampered")
        with self.assertRaisesRegex(ValueError, "Checksum mismatch"):
            bundle.verify(release)
        with self.assertRaisesRegex(ValueError, "Archive checksum"):
            bundle.unpack(archive, "0" * 64, self.root / "bad")

    def test_archive_paths_and_links_cannot_escape(self):
        for name, kind in (("../escape", tarfile.REGTYPE), ("/escape", tarfile.REGTYPE),
                           ("link", tarfile.SYMTYPE), ("device", tarfile.CHRTYPE)):
            archive = self.root / "bad.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                info = tarfile.TarInfo(name)
                info.type = kind
                info.linkname = "/etc/passwd"
                tar.addfile(info, io.BytesIO())
            with self.assertRaisesRegex(ValueError, "Unsafe archive"):
                bundle.unpack(archive, bundle.digest(archive), self.root / "out")

    def transaction(self):
        _, release = self.package()
        host = copy.deepcopy(self.fleet["hosts"][0])
        host["home"] = str(self.root / "home")
        host["data"] = host["home"] + "/nativelink/v1.8"
        service = Mock()
        service.worker.return_value = {"id": "old", "is_draining": False}
        service.drain.return_value = "old"
        instance = install.Installation(release, host, "ABCDE12345", service)
        instance.root.mkdir(parents=True)
        for name, data in config.render(host, SOURCE).items():
            (release / "hosts" / host["name"] / name).write_bytes(data)
            if name == "service":
                instance.service.parent.mkdir(parents=True)
                instance.service.write_bytes(data)
            else:
                (instance.root / name).write_bytes(data)
        manifest = json.loads((release / "manifest.json").read_text())
        manifest["files"] = {name: bundle.digest(release / name) for name in manifest["files"]}
        (release / "manifest.json").write_text(json.dumps(manifest))
        (instance.root / "nativelink").write_text("previous")
        instance.signature = Mock()
        instance.stop = Mock()
        instance.start = Mock()
        return instance

    def test_success_keeps_verified_previous_and_rollback_is_repeatable(self):
        instance = self.transaction()
        instance.deploy()
        self.assertEqual((instance.root / "nativelink").read_text(), "candidate")
        previous = instance.state["previous"]
        self.assertEqual((Path(previous["directory"]) / "nativelink").read_text(), "previous")
        for _ in range(2):
            instance.rollback()
            self.assertEqual((instance.root / "nativelink").read_text(), "previous")
        self.assertGreaterEqual(instance.signature.call_count, 6)

    def test_failed_action_restores_binary_config_and_service(self):
        instance = self.transaction()
        old_service = instance.service.read_bytes()
        instance.scheduler.healthy.side_effect = [RuntimeError("action failed"), "restored"]
        with self.assertRaisesRegex(RuntimeError, "action failed"):
            instance.deploy()
        self.assertEqual((instance.root / "nativelink").read_text(), "previous")
        self.assertEqual(instance.service.read_bytes(), old_service)
        self.assertNotIn("pending", json.loads(instance.state_path.read_text()))
        self.assertEqual(instance.scheduler.healthy.call_count, 2)

    def test_redeploy_keeps_original_rollback_snapshot(self):
        instance = self.transaction()
        instance.deploy()
        previous = instance.state["previous"]
        instance.stop.reset_mock()
        instance.deploy()
        self.assertEqual(instance.state["previous"], previous)
        instance.stop.assert_not_called()

    def test_drain_failure_never_restarts_or_replaces_worker(self):
        instance = self.transaction()
        instance.scheduler.drain.side_effect = RuntimeError("drain failed")
        with self.assertRaisesRegex(RuntimeError, "drain failed"):
            instance.deploy()
        instance.stop.assert_not_called()
        self.assertEqual((instance.root / "nativelink").read_text(), "previous")
        self.assertNotIn("pending", json.loads(instance.state_path.read_text()))

    def test_recovery_before_first_snapshot_checks_unchanged_baseline(self):
        instance = self.transaction()
        instance.recover_pending()
        instance.stop.assert_not_called()
        instance.scheduler.healthy.assert_called_once()
        self.assertEqual((instance.root / "nativelink").read_text(), "previous")

    def test_failed_recovery_remains_pending_and_blocks_next_deploy(self):
        instance = self.transaction()
        instance.scheduler.healthy.side_effect = RuntimeError("unhealthy")
        with self.assertRaisesRegex(RuntimeError, "unhealthy"):
            instance.deploy()
        self.assertIn("pending", json.loads(instance.state_path.read_text()))
        with self.assertRaisesRegex(RuntimeError, "Interrupted transaction"):
            instance.deploy()

    def test_signature_and_capacity_failures_do_not_stop_worker(self):
        instance = self.transaction()
        instance.signature.side_effect = RuntimeError("invalid signature")
        with self.assertRaisesRegex(RuntimeError, "invalid signature"):
            instance.deploy()
        instance.stop.assert_not_called()
        instance.signature.side_effect = None
        plist = plistlib.loads(instance.service.read_bytes())
        plist["EnvironmentVariables"]["NL_WORKER_SLOTS"] = "99"
        instance.service.write_bytes(plistlib.dumps(plist))
        with self.assertRaisesRegex(RuntimeError, "drift"):
            instance.deploy()
        instance.stop.assert_not_called()

    def test_mac_baseline_must_use_stable_signed_path(self):
        instance = self.transaction()
        plist = plistlib.loads(instance.service.read_bytes())
        plist["ProgramArguments"][0] = str(instance.root / "nativelink-legacy")
        instance.service.write_bytes(plistlib.dumps(plist))
        with self.assertRaisesRegex(RuntimeError, "stable nativelink path"):
            instance.preflight()
        instance.stop.assert_not_called()

    def test_tampered_snapshot_cannot_be_rolled_back(self):
        instance = self.transaction()
        instance.deploy()
        (Path(instance.state["previous"]["directory"]) / "nativelink").write_text("modified")
        with self.assertRaisesRegex(RuntimeError, "checksum mismatch"):
            instance.rollback()

    def test_cleanup_retains_current_previous_and_unowned_data(self):
        instance = self.transaction()
        instance.deploy()
        active = Path(instance.host["data"])
        active.mkdir(parents=True)
        (active / "content").write_text("active store")
        legacy = instance.root / "unknown-1.6.6"
        legacy.mkdir()
        (legacy / "data").write_text("unowned")
        retired = instance.root / "v-retired"
        retired.mkdir()
        (retired / "content").write_text("replaced store")
        instance.cleanup_store(str(retired))
        self.assertFalse(retired.exists())
        instance.cleanup_store(str(active))
        instance.cleanup()
        self.assertTrue((active / "content").exists())
        self.assertTrue((legacy / "data").exists())
        with self.assertRaisesRegex(RuntimeError, "Unsafe retired store"):
            instance.cleanup_store(str(self.root / "outside"))
        (instance.root / "v-link").symlink_to(legacy, target_is_directory=True)
        with self.assertRaisesRegex(RuntimeError, "Unsafe retired store"):
            instance.cleanup_store(str(instance.root / "v-link"))

    def test_retired_binary_is_deleted_only_if_recorded_bytes_still_match(self):
        instance = self.transaction()
        instance.deploy()
        old = instance.root / "nativelink-old"
        old.write_text("old")
        instance.state["superseded_binaries"] = [{"path": str(old), "sha256": bundle.digest(old)}]
        old.write_text("someone changed it")
        with self.assertRaisesRegex(RuntimeError, "changed since deployment"):
            instance.cleanup()
        self.assertTrue(old.exists())

    def test_rollout_stops_at_first_failure_and_fences_next_attempt(self):
        hosts = self.fleet["hosts"][:3]
        transport = Mock()
        events = []
        def command(host, phase, *_):
            events.append((host["name"], phase))
            if phase == "deploy" and host == hosts[1]:
                raise RuntimeError("health failed")
        transport.install.side_effect = command
        paths = {h["name"]: Path("/release") for h in hosts}
        state = self.root / "pending.json"
        with patch.object(controller, "fleet_ready"):
            with self.assertRaisesRegex(RuntimeError, "health failed"):
                controller.rollout(hosts, paths, transport, Mock(), "team", state)
            self.assertEqual(events, [(h["name"], "preflight") for h in hosts]
                             + [(h["name"], "deploy") for h in hosts[:2]])
            self.assertEqual(json.loads(state.read_text())["host"], hosts[1]["name"])
            with self.assertRaisesRegex(RuntimeError, "Interrupted rollout"):
                controller.rollout(hosts, paths, transport, Mock(), "team", state)

    def test_inventory_mismatch_and_other_host_outage_stop_rollout(self):
        scheduler = Mock()
        scheduler.workers.return_value = []
        with self.assertRaisesRegex(RuntimeError, "inventory mismatch"):
            controller.fleet_ready(scheduler, self.fleet["hosts"])

    def test_ssh_pins_host_keys_and_forwards_both_apis_only_to_loopback(self):
        transport = controller.Transport(Path("/key"), Path("/known-hosts"))
        with patch.object(controller.subprocess, "run") as command:
            transport.command(self.fleet["hosts"][0], ["python3", "install.py"], tunnel=True)
            argv = command.call_args.args[0]
            self.assertIn("StrictHostKeyChecking=yes", argv)
            self.assertIn("ExitOnForwardFailure=yes", argv)
            self.assertIn("127.0.0.1:19781:127.0.0.1:50071", argv)
            self.assertIn("127.0.0.1:19782:127.0.0.1:50051", argv)

    def test_registration_alone_is_not_a_health_check(self):
        scheduler = health.Scheduler("http://127.0.0.1:50071")
        scheduler.worker = Mock(return_value={"id": "new", "is_paused": False, "is_draining": False})
        with patch.object(health.subprocess, "run", side_effect=subprocess.CalledProcessError(1, "probe")) as probe:
            with self.assertRaises(subprocess.CalledProcessError):
                scheduler.healthy(self.fleet["hosts"][0], Path("probe"), "old")
            self.assertEqual(probe.call_args.args[0][-1], "new")

    def test_release_script_rejects_untrusted_builds(self):
        script = REPO / ".buildkite/steps/nativelink-release.sh"
        result = subprocess.run(["bash", str(script), "deploy"], capture_output=True,
                                env={**os.environ, "BUILDKITE": "true", "BUILDKITE_BRANCH": "feature"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"require a main-branch", result.stderr)

    def test_selection_handles_manual_unchanged_changed_and_diff_errors(self):
        bins = self.root / "commands"
        bins.mkdir()
        log = self.root / "uploaded"
        scripts = {
            "git": '#!/bin/bash\nif [[ "$3" == rev-parse ]]; then printf "%040d\\n" 1; else exit "$DIFF_RESULT"; fi\n',
            "buildkite-agent": '#!/bin/bash\nprintf "%s\\n" "$NATIVELINK_RELEASE_VERSION" > "$UPLOAD_LOG"\n',
        }
        for name, text in scripts.items():
            (bins / name).write_text(text)
            (bins / name).chmod(0o755)
        env = {**os.environ, "PATH": str(bins) + ":" + os.environ["PATH"],
               "BUILDKITE": "true", "BUILDKITE_BRANCH": "main", "BUILDKITE_PULL_REQUEST": "false",
               "BUILDKITE_BUILD_NUMBER": "123", "BUILDKITE_BUILD_CHECKOUT_PATH": str(REPO),
               "UPLOAD_LOG": str(log)}
        script = REPO / ".buildkite/steps/nativelink-release.sh"
        for manual, diff, success, uploaded in (("0", "0", True, False), ("0", "1", True, True),
                                               ("0", "128", False, False), ("1", "128", True, True)):
            if log.exists():
                log.unlink()
            result = subprocess.run(["bash", str(script), "select"], capture_output=True,
                                    env={**env, "NATIVELINK_RELEASE": manual, "DIFF_RESULT": diff})
            self.assertEqual(result.returncode == 0, success, result.stderr)
            self.assertEqual(log.exists(), uploaded)


if __name__ == "__main__":
    unittest.main()
