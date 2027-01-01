"""Exercise real files and transaction control with isolated service/scheduler adapters."""

import ast
import contextlib
import copy
import errno
import importlib.util
import io
import json
import os
from pathlib import Path
import plistlib
import re
import struct
import subprocess
import shlex
import sys
import tarfile
import tempfile
import types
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
import macos_metadata
from local_network_test import IdentityTests, LocalNetworkTests
from local_network_scan_test import LocalNetworkScanTests
from developer_tools_test import CheckTests, DecisionTests, InstallerTests, ParsingTests, RolloutTests
from hub_release_test import HubReleaseTests
from ephemeral_workers_test import EphemeralWorkerFleetTests
from worker_policy_test import WorkerPolicyTests
from log_rotation_test import LogReleaseMixin, LogWriterTests


class ReleaseTests(LogReleaseMixin, unittest.TestCase):
    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        self.network_check = stack.enter_context(patch.object(install, "check_local_network"))
        stack.enter_context(patch.object(install, "verify_macos_metadata"))
        self.temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.fleet = config.inventory(SOURCE / "release/hosts.json")
        # Fixture binaries are text stand-ins, not Mach-O. UUID uniqueness is
        # covered by macho_uuid_test and the tests that restore this method.
        self._uuid_patch = patch.object(install.Installation, "ensure_signed_uuid")
        self._uuid_patch.start()
        self.addCleanup(self._uuid_patch.stop)

    def test_network_preflight_checks_signed_candidate_each_time(self):
        instance = self.transaction()
        instance.preflight()
        instance.preflight()
        self.assertEqual(self.network_check.call_count, 2)
        self.network_check.assert_called_with(instance.release / "nativelink", instance.host)
        self.network_check.side_effect = RuntimeError("No route to host")
        with self.assertRaisesRegex(RuntimeError, "No route to host"):
            instance.deploy()
        instance.scheduler.drain.assert_not_called()
        instance.stop.assert_not_called()
        self.assertFalse(instance.state_path.exists())

    def test_grant_verifies_release_and_signature_before_probe(self):
        instance = self.transaction()
        instance.grant_local_network()
        instance.signature.assert_called_with(instance.release / "nativelink")
        self.network_check.assert_called_once_with(
            instance.release / "nativelink", instance.host, grant=True)
        self.network_check.reset_mock()
        instance.signature.side_effect = RuntimeError("wrong team")
        with self.assertRaisesRegex(RuntimeError, "wrong team"):
            instance.grant_local_network()
        self.network_check.assert_not_called()

    def test_missing_metadata_prevents_grant_and_drain(self):
        instance = self.transaction()
        with patch.object(install, "verify_macos_metadata", side_effect=RuntimeError("no embedded plist")):
            for command in (instance.grant_local_network, instance.deploy):
                with self.assertRaisesRegex(RuntimeError, "no embedded plist"):
                    command()
        self.network_check.assert_not_called()
        instance.scheduler.drain.assert_not_called()

    def test_metadata_is_a_declared_link_input_and_content_changes_the_action(self):
        build = self.root / "BUILD.bazel"
        original = 'rust_binary(\n    name = "nativelink",\n    srcs = ["main.rs"],\n)\n'
        build.write_text(original)
        macos_metadata.embed_build(build, SOURCE / "macos-worker-info.plist")
        first = build.read_text()
        self.assertIn('compile_data = [":nativelink_info_plist"]', first)
        self.assertIn('$(location :nativelink_info_plist)', first)
        self.assertIn('NSLocalNetworkUsageDescription', first)
        self.assertNotIn(str(SOURCE), first)
        changed = self.root / "changed.plist"
        changed.write_text((SOURCE / "macos-worker-info.plist").read_text().replace(
            "receive build work", "receive remote build work"))
        build.write_text(original)
        macos_metadata.embed_build(build, changed)
        self.assertNotEqual(first, build.read_text())

    def test_fleet_collects_network_failures_before_any_drain_or_fence(self):
        hosts = self.fleet["hosts"][:3]
        transport = controller.Transport(Path("/private/key"), Path("/private/known hosts"))
        transport.install = Mock(side_effect=[subprocess.CalledProcessError(1, "ssh"),
                                             None, subprocess.CalledProcessError(1, "ssh")])
        paths = {h["name"]: Path("/release") for h in hosts}
        state = self.root / "pending.json"
        output = io.StringIO()
        with patch.object(controller, "fleet_ready"), contextlib.redirect_stdout(output):
            with self.assertRaisesRegex(RuntimeError, "before any drain: anaplian, arbitrary"):
                controller.rollout(hosts, paths, transport, Mock(), "ABCDE12345", state)
        self.assertEqual([c.args[1] for c in transport.install.call_args_list], ["preflight"] * 3)
        self.assertFalse(state.exists())
        self.assertNotIn("/private/key", output.getvalue())
        self.assertIn("StrictHostKeyChecking=yes", output.getvalue())
        for host in (hosts[0], hosts[2]):
            self.assertIn(transport.grant_command(host, paths[host["name"]], "ABCDE12345"),
                          output.getvalue())

    def test_grant_controller_runs_from_workstation_without_fleet_state(self):
        with patch.object(controller, "controller_state_dir") as state, \
                patch.object(controller.Transport, "command") as command:
            controller.main(["grant-local-network", "--host", "anaplian", "--release", "/Users/brianduff/nativelink/releases/candidate",
                             "--identity", "/key", "--known-hosts", "/hosts", "--team", "6ZYE3S7J62"])
        state.assert_not_called()
        self.assertEqual(command.call_args.kwargs, {"tty": True})
        self.assertIn("grant_local_network", command.call_args.args[1])

    def test_grant_controller_rejects_unknown_hosts_and_uninstalled_releases(self):
        for host, release, message in (
                ("misspelled", "/Users/brianduff/nativelink/releases/candidate", "Unknown host: misspelled"),
                ("anaplian", "/tmp/candidate", "must name an installed release directory"),
                ("anaplian", "/Users/other/nativelink/releases/candidate",
                 "must name an installed release directory")):
            with self.subTest(host=host, release=release), \
                    patch.object(controller.Transport, "command") as command:
                with self.assertRaisesRegex(ValueError, message):
                    controller.main(["grant-local-network", "--host", host, "--release", release,
                                     "--identity", "/key", "--known-hosts", "/hosts", "--team", "6ZYE3S7J62"])
                command.assert_not_called()

    def package(self, version="123-" + "a" * 40, content="candidate", destination=None,
                platform="darwin-arm64"):
        binaries = self.root / f"bin-{version}"
        binaries.mkdir(exist_ok=True)
        for name in ("nativelink", "release-probe", "LICENSE"):
            (binaries / name).write_text(content)
        (binaries / "hub").mkdir(exist_ok=True)
        (binaries / "hub/nativelink").write_text("hub-" + content)
        output = self.root / f"artifacts-{version}"
        bundle.pack(REPO, binaries, output, version, platform)
        archive = output / f"{platform}.tar.gz"
        release = destination or (self.root / f"release-{version}")
        bundle.unpack(archive, bundle.digest(archive), release)
        return archive, release

    def test_packed_signer_starts_without_source_tree(self):
        _, release = self.package()
        result = subprocess.run(
            ["bash", str(release / "signer/sign-boss-app.sh")],
            cwd=self.root,
            text=True,
            capture_output=True,
        )
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("usage: sign-boss-app.sh preflight [--notary]", result.stderr)

    def test_linux_bundle_keeps_hub_artifact_separate_from_worker(self):
        _, release = self.package(platform="linux-x86_64")
        manifest = bundle.verify(release)
        self.assertEqual((release / "nativelink").read_text(), "candidate")
        self.assertEqual((release / "hub/nativelink").read_text(), "hub-candidate")
        self.assertEqual((release / "hub/hub.json5").read_bytes(),
                         (SOURCE / "hub.json5").read_bytes())
        self.assertIn("hub/worker-slots-exporter.py", manifest["files"])
        self.assertIn("hub/worker_identity.py", manifest["files"])
        (release / "hub/nativelink").write_text("tampered")
        with self.assertRaisesRegex(ValueError, "Checksum mismatch"):
            bundle.verify(release)

    def test_runtime_bundle_imports_worker_identity_without_source_tree(self):
        code = (
            "import sys\n"
            "sys.path.insert(0, sys.argv[1])\n"
            "import install\n"
            "import hub_install\n"
            "print('runtime imports ok')\n"
        )
        for platform in ("darwin-arm64", "linux-x86_64"):
            with self.subTest(platform=platform):
                _, release = self.package(
                    platform=platform,
                    destination=self.root / f"release-{platform}",
                )
                manifest = bundle.verify(release)
                self.assertIn("runtime/worker_identity.py", manifest["files"])
                result = subprocess.run(
                    [sys.executable, "-I", "-B", "-c", code, str(release / "runtime")],
                    cwd=self.root,
                    check=True,
                    text=True,
                    capture_output=True,
                )
                self.assertIn("runtime imports ok", result.stdout)

    def staged_release(self, host, version, content):
        release = Path(host["home"]) / "nativelink/releases" / version
        _, release = self.package(version=version, content=content, destination=release,
                                  platform=host["platform"])
        for name, data in config.render(host, SOURCE).items():
            (release / "hosts" / host["name"] / name).write_bytes(data)
        manifest = json.loads((release / "manifest.json").read_text())
        manifest["files"] = {name: bundle.digest(release / name) for name in manifest["files"]}
        (release / "manifest.json").write_text(json.dumps(manifest))
        return release

    def test_all_thirteen_hosts_preserve_capacity_and_paths(self):
        self.assertEqual(len(self.fleet["hosts"]), 13)
        self.assertEqual(sum(h["slots"] for h in self.fleet["hosts"]), 190)
        for host in self.fleet["hosts"]:
            files = config.render(host, SOURCE)
            cfg = files.get("worker.json5", files.get("worker-macos.json5"))
            self.assertEqual(config.capacity(host, cfg, files["service"]),
                             (host["slots"], host["store_cap"], host["data"]))
        zakalwe = next(h for h in self.fleet["hosts"] if h["name"] == "zakalwe")
        self.assertEqual(zakalwe["store_cap"], 25000000000)
        self.assertEqual(zakalwe["data"], "/Users/brianduff/nativelink-data/v1.8")

    def test_macos_plist_render_preserves_env_keys_and_worker_name(self):
        template = plistlib.loads((SOURCE / "com.brianduff.nativelink.plist").read_bytes())
        template_keys = set(template)
        template_env_keys = set(template["EnvironmentVariables"])
        macs = [host for host in self.fleet["hosts"] if host["platform"].startswith("darwin")]
        self.assertEqual([host["name"] for host in macs],
                         ["anaplian", "skaffen", "arbitrary", "determinist", "rascal",
                          "zakalwe", "gravitas", "killingtime"])
        required = config.macos_config_env_refs((SOURCE / "worker-macos.json5").read_text())
        self.assertIn("NL_WORKER_NAME", required)
        for host in macs:
            plist = plistlib.loads(config.render(host, SOURCE)["service"])
            env = plist["EnvironmentVariables"]
            self.assertEqual(env["NL_WORKER_NAME"], host["name"])
            self.assertEqual(set(plist), template_keys)
            self.assertEqual(set(env), template_env_keys)
            self.assertNotIn(f"NL_{host['name']}", env)
            self.assertEqual(env["NL_HUB_CLIENT_ADDRESS"], f"{host['hub_host']}:50051")
            self.assertEqual(plist["ProgramArguments"][0], f"{host['home']}/nativelink/nativelink")
            config.check_macos_plist_env(plist, required)

    def test_preflight_fails_when_rendered_macos_plist_drops_config_env(self):
        instance = self.transaction()
        path = instance.release / "hosts" / instance.host["name"] / "service"
        plist = plistlib.loads(path.read_bytes())
        env = plist["EnvironmentVariables"]
        env[f"NL_{instance.host['name']}"] = env.pop("NL_WORKER_NAME")
        path.write_bytes(plistlib.dumps(plist))
        manifest = json.loads((instance.release / "manifest.json").read_text())
        manifest["files"] = {name: bundle.digest(instance.release / name) for name in manifest["files"]}
        (instance.release / "manifest.json").write_text(json.dumps(manifest))
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            with self.assertRaisesRegex(RuntimeError, "NL_WORKER_NAME"):
                instance.preflight()
        self.assertIn("preflight config diff on anaplian (service)", stdout.getvalue())
        instance.stop.assert_not_called()

    def test_linux_hosts_render_declared_slots_independently_of_template(self):
        linux = [h for h in self.fleet["hosts"] if h["platform"].startswith("linux")]
        self.assertEqual({h["name"] for h in linux},
                         {"empiricist", "zoologist", "diziet", "ethicsgradient", "headcrash"})
        expected_slots = {"empiricist": 20, "zoologist": 3, "diziet": 3, "ethicsgradient": 24, "headcrash": 16}
        template = (SOURCE / "headcrash-worker/worker.json5").read_text()
        template_slots = re.search(r"max_inflight_tasks:\s*(\d+)", template)
        self.assertIsNotNone(template_slots)
        for host in linux:
            files = config.render(host, SOURCE)
            text = files["worker.json5"].decode()
            self.assertIn(f"max_inflight_tasks: {host['slots']}", text)
            self.assertIn(f'cpu_count: {{ values: ["{host["slots"]}"] }}', text)
            self.assertEqual(config.capacity(host, files["worker.json5"], files["service"]),
                             (host["slots"], host["store_cap"], host["data"]))
            self.assertEqual(host["slots"], expected_slots[host["name"]])
            if host["slots"] != int(template_slots[1]):
                self.assertNotIn(f"max_inflight_tasks: {template_slots[1]}",
                                 re.sub(r"//[^\n]*", "", text))
                self.assertNotIn(f'cpu_count: {{ values: ["{template_slots[1]}"] }}', text)

    def test_linux_slot_render_rejects_duplicate_fields(self):
        template = (SOURCE / "headcrash-worker/worker.json5").read_text()
        with self.assertRaisesRegex(ValueError, "once"):
            config._replace_linux_slots(template + "\nmax_inflight_tasks: 1\n", 18)
        with self.assertRaisesRegex(ValueError, "once"):
            config._replace_linux_slots("// max_inflight_tasks: 12\n" + template, 16)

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
                legacy = plistlib.loads(data)
                for key in ("StandardOutPath", "StandardErrorPath"):
                    legacy[key] = str(Path(host["home"]) / "Library/Logs/nativelink/nativelink.log")
                instance.service.write_bytes(plistlib.dumps(legacy))
            elif name not in install.log_service.FILES:
                (instance.root / name).write_bytes(data)
        manifest = json.loads((release / "manifest.json").read_text())
        manifest["files"] = {name: bundle.digest(release / name) for name in manifest["files"]}
        (release / "manifest.json").write_text(json.dumps(manifest))
        (instance.root / "nativelink").write_text("previous")
        instance.signature = Mock()
        instance.stop = Mock()
        instance.start = Mock()
        instance._service_active = Mock(return_value=True)
        instance._ensure_logger_started = Mock()
        return instance

    def scheduler_worker_row(self, host_name, slots, worker_id, draining=False, running=0,
                             paused=False):
        return {
            "id": worker_id,
            "max_inflight_tasks": slots,
            "is_paused": paused,
            "is_draining": draining,
            "running_actions": running,
            "platform_properties": {"worker-host": host_name},
        }

    def live_scheduler(self, rows):
        scheduler = health.Scheduler("http://127.0.0.1:50071")

        def workers():
            return [copy.deepcopy(row) for row in rows]

        def set_drain(worker_id, enabled):
            for row in rows:
                if row["id"] == worker_id:
                    row["is_draining"] = bool(enabled)
                    if enabled:
                        row["running_actions"] = 0

        scheduler.workers = workers
        scheduler.set_drain = set_drain
        return scheduler

    def linux_transaction(self, slots=None, scheduler=None):
        _, release = self.package(version="1-" + "d" * 40, platform="linux-x86_64")
        host = copy.deepcopy(next(h for h in self.fleet["hosts"] if h["name"] == "headcrash"))
        host["home"] = str(self.root / "linux-home")
        if slots is not None:
            host["slots"] = slots
        service = scheduler or Mock()
        if scheduler is None:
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
        sandbox = instance.root / "action-sandbox.sh"
        sandbox.write_text("#!/bin/sh\n")
        sandbox.chmod(0o755)
        instance.signature = Mock()
        instance.stop = Mock()
        instance.start = Mock()
        instance.active_binary = Mock(return_value=instance.root / "nativelink")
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

    def test_planned_capacity_change_is_preflight_config_update(self):
        instance = self.linux_transaction()
        instance.deploy()
        host = copy.deepcopy(instance.host)
        host["slots"] = 18
        rel = self.staged_release(host, "2-" + "b" * 40, "next")
        nxt = install.Installation(rel, host, "ABCDE12345", instance.scheduler)
        nxt.signature = Mock()
        nxt.stop = Mock()
        nxt.start = Mock()
        nxt.active_binary = Mock(return_value=instance.root / "nativelink")
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            nxt.preflight()
        output = stdout.getvalue()
        self.assertIn("preflight planned capacity update on headcrash", output)
        self.assertIn("max_inflight_tasks: 16", output)
        self.assertIn("max_inflight_tasks: 18", output)
        nxt.scheduler.worker.assert_called_with(nxt.host, expected_slots=16)
        nxt.stop.assert_not_called()

    def test_planned_mac_slot_change_is_preflight_config_update(self):
        mac = self.transaction()
        mac.deploy()
        mac_host = copy.deepcopy(mac.host)
        mac_host["slots"] = 18
        mac_rel = self.staged_release(mac_host, "2-" + "c" * 40, "mac-next")
        mac_nxt = install.Installation(mac_rel, mac_host, "ABCDE12345", mac.scheduler)
        mac_nxt.signature = Mock()
        mac_nxt.stop = Mock()
        mac_nxt.start = Mock()
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            mac_nxt.preflight()
        self.assertIn("preflight planned capacity update on anaplian", stdout.getvalue())
        mac_nxt.stop.assert_not_called()

    def test_hand_edited_capacity_and_path_still_fail_preflight(self):
        instance = self.linux_transaction()
        instance.deploy()
        instance.stop.reset_mock()
        text = (instance.root / "worker.json5").read_text()
        (instance.root / "worker.json5").write_text(
            text.replace("max_inflight_tasks: 16", "max_inflight_tasks: 15"))
        with self.assertRaisesRegex(RuntimeError, "drift"):
            instance.preflight()
        instance.stop.assert_not_called()

        host = copy.deepcopy(instance.host)
        host["slots"] = 18
        rel = self.staged_release(host, "2-" + "b" * 40, "next")
        nxt = install.Installation(rel, host, "ABCDE12345", instance.scheduler)
        nxt.signature = Mock()
        nxt.active_binary = Mock(return_value=instance.root / "nativelink")
        with self.assertRaisesRegex(RuntimeError, "drift"):
            nxt.preflight()

        (instance.root / "worker.json5").write_text(text)
        moved = copy.deepcopy(instance.host)
        moved["data"] = moved["data"] + "-moved"
        moved_rel = self.staged_release(moved, "3-" + "c" * 40, "moved")
        moved_inst = install.Installation(moved_rel, moved, "ABCDE12345", instance.scheduler)
        moved_inst.signature = Mock()
        moved_inst.active_binary = Mock(return_value=instance.root / "nativelink")
        with self.assertRaisesRegex(RuntimeError, "drift"):
            moved_inst.preflight()
        instance.stop.assert_not_called()

    def test_fleet_ready_allows_installed_or_declared_slots(self):
        host = copy.deepcopy(next(h for h in self.fleet["hosts"] if h["name"] == "headcrash"))
        host["installed_slots"] = 12
        host["slots"] = 16
        rows = [self.scheduler_worker_row("headcrash", 12, "old")]
        scheduler = self.live_scheduler(rows)
        controller.fleet_ready(scheduler, [host])
        rows[0] = self.scheduler_worker_row("headcrash", 16, "new")
        controller.fleet_ready(scheduler, [host])
        rows[0] = self.scheduler_worker_row("headcrash", 11, "drift")
        with self.assertRaisesRegex(RuntimeError, "Slot drift"):
            controller.fleet_ready(scheduler, [host])

    def _headcrash_16_over_12(self, scheduler):
        installed = self.linux_transaction(slots=12)
        installed.deploy()
        host = copy.deepcopy(installed.host)
        host["slots"] = 16
        rel = self.staged_release(host, "2-" + "e" * 40, "next-16")
        nxt = install.Installation(rel, host, "ABCDE12345", scheduler)
        nxt.signature = Mock()
        nxt.stop = Mock()
        nxt.start = Mock()
        nxt.active_binary = Mock(return_value=installed.root / "nativelink")
        return installed, nxt, host, rel

    def test_planned_12_to_16_deploy_with_real_scheduler(self):
        rows = [self.scheduler_worker_row("headcrash", 12, "old")]
        scheduler = self.live_scheduler(rows)
        installed, nxt, host, _rel = self._headcrash_16_over_12(scheduler)

        def start():
            rows[0] = self.scheduler_worker_row("headcrash", 16, "new")

        nxt.start.side_effect = start
        with patch.object(health.subprocess, "run"):
            nxt.deploy()
        text = re.sub(r"//[^\n]*", "", (installed.root / "worker.json5").read_text())
        self.assertIn("max_inflight_tasks: 16", text)
        self.assertNotIn("max_inflight_tasks: 12", text)
        self.assertEqual(json.loads(installed.state_path.read_text())["version"], "2-" + "e" * 40)

    def test_failed_12_to_16_deploy_restores_installed_slots(self):
        rows = [self.scheduler_worker_row("headcrash", 12, "old")]
        scheduler = self.live_scheduler(rows)
        installed, nxt, _host, _rel = self._headcrash_16_over_12(scheduler)
        starts = []

        def start():
            starts.append(1)
            if len(starts) == 1:
                rows[0] = self.scheduler_worker_row("headcrash", 16, "new")
            else:
                rows[0] = self.scheduler_worker_row("headcrash", 12, "restored")

        nxt.start.side_effect = start
        probes = []

        def probe(*_args, **_kwargs):
            probes.append(1)
            if len(probes) == 1:
                raise subprocess.CalledProcessError(1, "probe")

        with patch.object(health.subprocess, "run", side_effect=probe):
            with self.assertRaises(install.RestoredAfterFailure):
                nxt.deploy()
        text = re.sub(r"//[^\n]*", "", (installed.root / "worker.json5").read_text())
        self.assertIn("max_inflight_tasks: 12", text)
        self.assertNotIn("max_inflight_tasks: 16", text)
        saved = json.loads(installed.state_path.read_text())
        self.assertNotIn("pending", saved)
        self.assertEqual(saved["version"], "1-" + "d" * 40)

    def test_rollout_and_deploy_12_to_16_with_real_scheduler(self):
        rows = [
            self.scheduler_worker_row("headcrash", 12, "hc-old"),
            self.scheduler_worker_row("empiricist", 20, "em"),
        ]
        scheduler = self.live_scheduler(rows)
        installed, nxt, host, rel = self._headcrash_16_over_12(scheduler)
        host["installed_slots"] = 12
        other = copy.deepcopy(next(h for h in self.fleet["hosts"] if h["name"] == "empiricist"))
        other["installed_slots"] = other["slots"]
        transport = Mock()

        def start():
            rows[0] = self.scheduler_worker_row("headcrash", 16, "hc-new")

        nxt.start.side_effect = start

        def install_cmd(target, command, release, team, pending_release=None):
            if target["name"] != "headcrash":
                return
            if command == "preflight":
                nxt.preflight()
                return
            if command == "deploy":
                with patch.object(health.subprocess, "run"):
                    nxt.deploy()

        transport.install.side_effect = install_cmd
        state = self.root / "pending.json"
        controller.rollout(
            [host, other],
            {host["name"]: rel, other["name"]: Path("/release-em")},
            transport, scheduler, "ABCDE12345", state)
        self.assertFalse(state.exists())
        self.assertEqual(host["installed_slots"], 16)
        text = re.sub(r"//[^\n]*", "", (installed.root / "worker.json5").read_text())
        self.assertIn("max_inflight_tasks: 16", text)
        self.assertEqual(
            [call.args[1] for call in transport.install.call_args_list],
            ["preflight", "preflight", "deploy", "deploy"])

    def test_unrecorded_release_accepts_declared_previous_slots_and_rejects_drift(self):
        rows = [self.scheduler_worker_row("headcrash", 12, "hc-old")]
        scheduler = self.live_scheduler(rows)
        host = copy.deepcopy(next(h for h in self.fleet["hosts"] if h["name"] == "headcrash"))
        self.assertEqual(host["slots"], 16)
        self.assertEqual(host["previous_slots"], 12)
        host["home"] = str(self.root / "linux-unrecorded")
        rel = self.staged_release(host, "1-" + "f" * 40, "next-16")
        inst = install.Installation(rel, host, "ABCDE12345", scheduler)
        inst.root.mkdir(parents=True, exist_ok=True)
        # Empty release-state.json (no recorded release) with a live 12-slot config.
        inst.state_path.write_text("{}\n")
        inst.state = {}
        live_12_host = copy.deepcopy(host)
        live_12_host["slots"] = 12
        live_12_files = config.render(live_12_host, SOURCE)
        (inst.root / "worker.json5").write_bytes(live_12_files["worker.json5"])
        inst.service.parent.mkdir(parents=True)
        inst.service.write_bytes(live_12_files["service"])
        (inst.root / "nativelink").write_text("previous")
        sandbox = inst.root / "action-sandbox.sh"
        sandbox.write_text("#!/bin/sh\n")
        sandbox.chmod(0o755)
        inst.signature = Mock()
        inst.stop = Mock()
        inst.start = Mock()
        inst.active_binary = Mock(return_value=inst.root / "nativelink")

        # A third slot count (11) is rejected as drift.
        (inst.root / "worker.json5").write_text(
            live_12_files["worker.json5"].decode().replace(
                "max_inflight_tasks: 12", "max_inflight_tasks: 11"))
        with self.assertRaisesRegex(RuntimeError, "drift"):
            inst.preflight()
        inst.stop.assert_not_called()

        # A mismatched store_cap with 12 slots is also rejected as drift.
        (inst.root / "worker.json5").write_text(
            live_12_files["worker.json5"].decode().replace(
                f"max_bytes: {host['store_cap']}", "max_bytes: 999999"))
        with self.assertRaisesRegex(RuntimeError, "drift"):
            inst.preflight()
        inst.stop.assert_not_called()

        # Restore exact 12-slot live config matching previous_slots, same cap and path.
        (inst.root / "worker.json5").write_bytes(live_12_files["worker.json5"])
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            inst.preflight()
        self.assertIn("preflight planned capacity update on headcrash", stdout.getvalue())
        inst.stop.assert_not_called()

        def start():
            rows[0] = self.scheduler_worker_row("headcrash", 16, "hc-new")

        inst.start.side_effect = start
        with patch.object(health.subprocess, "run"):
            inst.deploy()
        text = re.sub(r"//[^\n]*", "", (inst.root / "worker.json5").read_text())
        self.assertIn("max_inflight_tasks: 16", text)
        self.assertNotIn("max_inflight_tasks: 12", text)
        self.assertEqual(json.loads(inst.state_path.read_text())["version"], "1-" + "f" * 40)

        # Once a release is recorded, previous_slots is ignored: reverting live
        # config back to 12 fails preflight as drift.
        (inst.root / "worker.json5").write_bytes(live_12_files["worker.json5"])
        after = install.Installation(rel, host, "ABCDE12345", scheduler)
        after.signature = Mock()
        after.stop = Mock()
        after.active_binary = Mock(return_value=inst.root / "nativelink")
        with self.assertRaisesRegex(RuntimeError, "drift"):
            after.preflight()
        after.stop.assert_not_called()

    def test_inventory_rejects_invalid_previous_slots(self):
        for bad in (0, -1, True, "12"):
            fleet = copy.deepcopy(self.fleet)
            fleet["hosts"][0]["previous_slots"] = bad
            path = self.root / "bad-hosts.json"
            path.write_text(json.dumps(fleet))
            with self.assertRaisesRegex(ValueError, "Invalid previous_slots"):
                config.inventory(path)

    def test_recover_drains_live_slots_when_rollback_release_and_snapshot_have_old_slots(self):
        rows = [self.scheduler_worker_row("headcrash", 12, "hc-12")]
        scheduler = self.live_scheduler(rows)
        drain_calls = []
        orig_set_drain = scheduler.set_drain

        def record_drain(worker_id, enabled):
            drain_calls.append((worker_id, enabled))
            orig_set_drain(worker_id, enabled)

        scheduler.set_drain = record_drain

        installed = self.linux_transaction(slots=12)
        installed.deploy()
        rel_12 = installed.release
        host_12 = copy.deepcopy(installed.host)

        # Simulate an interrupted 16-slot candidate: pending snapshot has 12 slots,
        # live config on disk and scheduler registration both have 16 slots.
        host_16 = copy.deepcopy(host_12)
        host_16["slots"] = 16
        rel_16 = self.staged_release(host_16, "2-" + "e" * 40, "candidate-16")
        snap_12, _ = installed.snapshot()
        state = json.loads(installed.state_path.read_text())
        state["pending"] = snap_12
        state["pending_release"] = str(rel_16)
        install.save(installed.state_path, state)
        (installed.root / "worker.json5").write_bytes(
            config.render(host_16, SOURCE)["worker.json5"])
        rows[0] = self.scheduler_worker_row("headcrash", 16, "hc-16", running=1)

        # Recover using the known-good 12-slot release (`rollback --release <rel_12>`):
        # both self.host["slots"] and restored_slots are 12, while the live worker is 16.
        rec = install.Installation(rel_12, host_12, "ABCDE12345", scheduler,
                                   pending_release=rel_16)
        rec.signature = Mock()
        events = []
        rec.stop = Mock(side_effect=lambda: events.append(("stop", list(drain_calls))))

        def start():
            events.append(("start", list(drain_calls)))
            rows[0] = self.scheduler_worker_row("headcrash", 12, "hc-restored")

        rec.start = Mock(side_effect=start)
        rec.active_binary = Mock(return_value=installed.root / "nativelink")
        with patch.object(health.subprocess, "run"):
            rec.recover_pending()

        self.assertEqual(drain_calls, [("hc-16", True)])
        self.assertEqual(events[0], ("stop", [("hc-16", True)]))
        text = re.sub(r"//[^\n]*", "", (installed.root / "worker.json5").read_text())
        self.assertIn("max_inflight_tasks: 12", text)
        self.assertNotIn("max_inflight_tasks: 16", text)

        # Unreadable live config during recover() must not block restoring the snapshot.
        (installed.root / "worker.json5").write_text("corrupt-unparseable-config")
        rows[0] = self.scheduler_worker_row("headcrash", 12, "hc-restored")
        rec2 = install.Installation(rel_12, host_12, "ABCDE12345", scheduler)
        rec2.signature = Mock()
        rec2.stop = Mock()
        rec2.start = Mock(side_effect=lambda: rows.__setitem__(
            0, self.scheduler_worker_row("headcrash", 12, "hc-restored-2")))
        rec2.active_binary = Mock(return_value=installed.root / "nativelink")
        with patch.object(health.subprocess, "run"):
            rec2.recover(snap_12)
        text = re.sub(r"//[^\n]*", "", (installed.root / "worker.json5").read_text())
        self.assertIn("max_inflight_tasks: 12", text)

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

    def test_annotate_installed_slots_skips_already_set(self):
        host = {"name": "headcrash", "slots": 16, "installed_slots": 12}
        transport = Mock()
        controller.annotate_installed_slots([host], transport)
        transport.installed_slots.assert_not_called()
        unset = {"name": "headcrash", "slots": 16}
        transport.installed_slots.return_value = 12
        controller.annotate_installed_slots([unset], transport)
        self.assertEqual(unset["installed_slots"], 12)

    def test_installed_slots_reads_live_linux_and_macos_configs(self):
        transport = controller.Transport(Path("/key"), Path("/known-hosts"))
        linux = copy.deepcopy(next(h for h in self.fleet["hosts"] if h["name"] == "headcrash"))
        linux["slots"] = 12
        mac = copy.deepcopy(self.fleet["hosts"][0])
        mac["slots"] = 14
        linux_bytes = config.render(linux, SOURCE)["worker.json5"]
        mac_bytes = config.render(mac, SOURCE)["service"]
        with patch.object(controller.subprocess, "run") as command:
            command.return_value = types.SimpleNamespace(stdout=linux_bytes)
            self.assertEqual(transport.installed_slots(linux), 12)
            argv = command.call_args.args[0]
            kwargs = command.call_args.kwargs
            self.assertEqual(argv[-1], f"cat {linux['home']}/nativelink/worker.json5")
            self.assertEqual(kwargs.get("stdout"), subprocess.PIPE)
            self.assertNotIn("capture_output", kwargs)
            self.assertNotIn("stderr", kwargs)
            command.return_value = types.SimpleNamespace(stdout=mac_bytes)
            self.assertEqual(transport.installed_slots(mac), 14)
            argv = command.call_args.args[0]
            kwargs = command.call_args.kwargs
            self.assertEqual(
                argv[-1],
                f"cat {mac['home']}/Library/LaunchAgents/com.brianduff.nativelink.plist")
            self.assertEqual(kwargs.get("stdout"), subprocess.PIPE)
            self.assertNotIn("capture_output", kwargs)
            self.assertNotIn("stderr", kwargs)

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
            "buildkite-agent": '#!/bin/bash\nprintf "%s\\n" "$NATIVELINK_RELEASE_VERSION" > "$UPLOAD_LOG"\ncat > "${UPLOAD_LOG}.pipeline"\n',
        }
        for name, text in scripts.items():
            (bins / name).write_text(text)
            (bins / name).chmod(0o755)
        env = {**os.environ, "PATH": str(bins) + ":" + os.environ["PATH"],
               "BUILDKITE": "true", "BUILDKITE_BRANCH": "main", "BUILDKITE_PULL_REQUEST": "false",
               "BUILDKITE_BUILD_NUMBER": "123", "BUILDKITE_BUILD_CHECKOUT_PATH": str(REPO),
               "UPLOAD_LOG": str(log)}
        script = REPO / ".buildkite/steps/nativelink-release.sh"
        for manual, diff, automatic, success, uploaded in (
                ("0", "0", "1", True, False), ("0", "1", "1", True, True),
                ("0", "128", "1", False, False), ("1", "128", "1", True, True),
                ("1", "0", "0", True, True)):
            if log.exists():
                log.unlink()
            result = subprocess.run(["bash", str(script), "select"], capture_output=True,
                                    env={**env, "NATIVELINK_RELEASE": manual, "DIFF_RESULT": diff,
                                         "NATIVELINK_WORKER_AUTO_ROLLOUT": automatic})
            self.assertEqual(result.returncode == 0, success, result.stderr)
            self.assertEqual(log.exists(), uploaded)
            if uploaded:
                pipeline = Path(str(log) + ".pipeline").read_text()
                self.assertIn('key: "nativelink-deploy"', pipeline)
                self.assertIn('block: "Roll out NativeLink hub', pipeline)
                self.assertEqual('key: "nativelink-approve"' in pipeline, automatic == "0")


    def test_controller_rejects_wrong_account_and_home_before_touching_state(self):
        fake_home = self.root / "publisher-home"
        fake_home.mkdir()
        other_home = self.root / "bduff-home"
        other_home.mkdir()
        wrong_pw = types.SimpleNamespace(pw_name="bduff", pw_dir=str(other_home))
        good_pw = types.SimpleNamespace(pw_name="nativelink-publisher", pw_dir=str(fake_home))
        with patch.object(controller.socket, "gethostname", return_value="headcrash"):
            with patch.object(controller.os, "getuid", return_value=1001), \
                 patch.object(controller.pwd, "getpwuid", return_value=wrong_pw), \
                 patch.object(controller.Path, "home", return_value=other_home):
                with self.assertRaisesRegex(RuntimeError, "nativelink-publisher"):
                    controller.main(["rollback", "--identity", "/k", "--known-hosts", "/kh",
                                     "--team", "ABCDE12345"])
                self.assertFalse((other_home / "nativelink-release").exists())
            with patch.object(controller.os, "getuid", return_value=0):
                with self.assertRaisesRegex(RuntimeError, "not root"):
                    controller.controller_state_dir(self.fleet)
            with patch.object(controller.os, "getuid", return_value=1002), \
                 patch.object(controller.pwd, "getpwuid", return_value=good_pw), \
                 patch.object(controller.Path, "home", return_value=other_home):
                with self.assertRaisesRegex(RuntimeError, "HOME"):
                    controller.controller_state_dir(self.fleet)
            with patch.object(controller.os, "getuid", return_value=1002), \
                 patch.object(controller.pwd, "getpwuid", return_value=good_pw), \
                 patch.object(controller.Path, "home", return_value=fake_home):
                self.assertEqual(controller.controller_state_dir(self.fleet),
                                 fake_home / "nativelink-release")

    def test_rollback_without_host_or_pending_fails_with_clear_message(self):
        state = self.root / "pending.json"
        args = types.SimpleNamespace(host=None, release=None, team="ABCDE12345")
        with self.assertRaisesRegex(ValueError, "No pending rollout recorded"):
            controller.rollback_host(self.fleet, args, Mock(), state)
        args.host = "no-such-host"
        with self.assertRaisesRegex(ValueError, "Unknown host"):
            controller.rollback_host(self.fleet, args, Mock(), state)

    def test_failed_deploy_preserves_previous_rollback_target_and_owns_failed_artifacts(self):
        instance = self.transaction()
        host = instance.host
        rel_a = self.staged_release(host, "1-" + "a" * 40, "version-a")
        rel_b = self.staged_release(host, "2-" + "b" * 40, "version-b")
        rel_c = self.staged_release(host, "3-" + "c" * 40, "version-c")
        rel_d = self.staged_release(host, "4-" + "d" * 40, "version-d")

        def make_inst(rel):
            inst = install.Installation(rel, host, "ABCDE12345", instance.scheduler)
            inst.signature = Mock()
            inst.stop = Mock()
            inst.start = Mock()
            inst._service_active = Mock(return_value=True)
            inst._ensure_logger_started = Mock()
            return inst

        make_inst(rel_a).deploy()
        inst_b = make_inst(rel_b)
        inst_b.deploy()
        snap_a_dir = inst_b.state["previous"]["directory"]
        self.assertEqual((Path(snap_a_dir) / "nativelink").read_text(), "version-a")

        instance.scheduler.healthy.side_effect = [RuntimeError("c failed"), "restored-b"]
        inst_c = make_inst(rel_c)
        with self.assertRaisesRegex(install.RestoredAfterFailure, "c failed"):
            inst_c.deploy()
        instance.scheduler.healthy.side_effect = None

        self.assertEqual((instance.root / "nativelink").read_text(), "version-b")
        saved = json.loads(instance.state_path.read_text())
        self.assertEqual(saved["version"], "2-" + "b" * 40)
        self.assertEqual(saved["release"], str(rel_b))
        self.assertEqual(saved["previous"]["directory"], snap_a_dir)
        self.assertEqual(saved["previous_release"], str(rel_a))
        self.assertIn(str(rel_c), saved["owned_releases"])
        self.assertEqual(len(saved["owned_snapshots"]), 2)
        restored_snap = next(Path(s["directory"]) for s in saved["owned_snapshots"]
                             if s["directory"] != snap_a_dir)
        self.assertTrue(restored_snap.exists())

        # Explicit rollback goes one release back to A, and repeating stays on A.
        for _ in range(2):
            make_inst(rel_b).rollback()
            self.assertEqual((instance.root / "nativelink").read_text(), "version-a")

        # Next successful deploy cleans up the failed candidate release and restored snapshot.
        make_inst(rel_d).deploy()
        self.assertFalse(restored_snap.exists())
        self.assertFalse(rel_c.exists())

    def test_interrupted_deploy_recovery_matches_auto_restore_and_tracks_cleanup(self):
        instance = self.transaction()
        host = instance.host
        rel_a = self.staged_release(host, "1-" + "a" * 40, "version-a")
        rel_b = self.staged_release(host, "2-" + "b" * 40, "version-b")
        rel_c = self.staged_release(host, "3-" + "c" * 40, "version-c")

        def make_inst(rel):
            inst = install.Installation(rel, host, "ABCDE12345", instance.scheduler)
            inst.signature = Mock()
            inst.stop = Mock()
            inst.start = Mock()
            inst._service_active = Mock(return_value=True)
            inst._ensure_logger_started = Mock()
            return inst

        make_inst(rel_a).deploy()
        inst_b = make_inst(rel_b)
        inst_b.deploy()
        snap_a_dir = inst_b.state["previous"]["directory"]

        # Simulate a SIGKILL after saving pending snapshot during deploy of C.
        inst_c = make_inst(rel_c)
        snap_b, _ = inst_c.snapshot()
        inst_c.state["pending"] = snap_b
        inst_c.state["pending_release"] = str(rel_c)
        install.save(inst_c.state_path, inst_c.state)
        (instance.root / "nativelink").write_text("partial-c")

        make_inst(rel_c).recover_pending()
        self.assertEqual((instance.root / "nativelink").read_text(), "version-b")
        saved = json.loads(instance.state_path.read_text())
        self.assertNotIn("pending", saved)
        self.assertEqual(saved["version"], "2-" + "b" * 40)
        self.assertEqual(saved["release"], str(rel_b))
        self.assertEqual(saved["previous"]["directory"], snap_a_dir)
        self.assertEqual(saved["previous_release"], str(rel_a))
        self.assertIn(str(rel_c), saved["owned_releases"])
        self.assertTrue(any(s["directory"] == snap_b["directory"]
                            for s in saved["owned_snapshots"]))

        # Further explicit rollback restores A, and repeating stays on A.
        for _ in range(2):
            make_inst(rel_b).rollback()
            self.assertEqual((instance.root / "nativelink").read_text(), "version-a")

    def test_cleanup_error_does_not_fail_healthy_deploy_or_wedge_later_cleanups(self):
        instance = self.transaction()
        host = instance.host
        rel_a = self.staged_release(host, "1-" + "a" * 40, "version-a")
        rel_b = self.staged_release(host, "2-" + "b" * 40, "version-b")
        rel_c = self.staged_release(host, "3-" + "c" * 40, "version-c")

        def make_inst(rel):
            inst = install.Installation(rel, host, "ABCDE12345", instance.scheduler)
            inst.signature = Mock()
            inst.stop = Mock()
            inst.start = Mock()
            inst._service_active = Mock(return_value=True)
            inst._ensure_logger_started = Mock()
            return inst

        make_inst(rel_a).deploy()
        old_bin = instance.root / "nativelink-legacy"
        old_bin.write_text("original")
        state = json.loads(instance.state_path.read_text())
        state["superseded_binaries"] = [{"path": str(old_bin), "sha256": bundle.digest(old_bin)}]
        install.save(instance.state_path, state)
        old_bin.write_text("tampered")

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            make_inst(rel_b).deploy()
        self.assertIn("WARNING: post-deploy cleanup failed", stderr.getvalue())
        self.assertEqual((instance.root / "nativelink").read_text(), "version-b")
        saved = json.loads(instance.state_path.read_text())
        # Earlier snapshot cleanup was already persisted before the superseded binary error.
        self.assertEqual(len(saved["owned_snapshots"]), 1)

        # Fix the binary and also simulate an already-removed snapshot entry; cleanup must not wedge.
        old_bin.unlink()
        missing_snap = {"directory": str(instance.root / "release-snapshots/already-gone"),
                        "data": host["data"], "version": "old", "files": {}}
        saved["owned_snapshots"].append(missing_snap)
        install.save(instance.state_path, saved)
        make_inst(rel_c).deploy()
        final_state = json.loads(instance.state_path.read_text())
        self.assertEqual(len(final_state["owned_snapshots"]), 1)
        self.assertEqual(final_state["superseded_binaries"], [])

    def test_rollout_clears_fence_on_restored_failure_and_keeps_fence_on_unrecovered_failure(self):
        hosts = self.fleet["hosts"][:2]
        paths = {h["name"]: Path("/release") for h in hosts}
        state = self.root / "pending.json"
        transport = Mock()
        transport.install.side_effect = [None, None, controller.DeployRestoredError("restored")]
        with patch.object(controller, "fleet_ready"):
            with self.assertRaises(controller.DeployRestoredError):
                controller.rollout(hosts, paths, transport, Mock(), "team", state)
            self.assertFalse(state.exists())

    def test_static_hosts_render_the_template_tier_labels_with_or_without_a_tier(self):
        template = (SOURCE / "headcrash-worker/worker.json5").read_text()
        labels = [line for line in template.splitlines()
                  if line.strip().startswith(("worker_tier:", "local_only:"))]
        for host in self.fleet["hosts"]:
            with self.subTest(host=host["name"]):
                files = config.render(host, SOURCE)
                self.assertEqual(config.render({**host, "tier": "local"}, SOURCE), files)
                if host["platform"].startswith("linux"):
                    lines = files["worker.json5"].decode().splitlines()
                    self.assertEqual(
                        [line for line in lines
                         if line.strip().startswith(("worker_tier:", "local_only:"))], labels)

    def test_spot_rendering_differs_from_static_only_in_the_tier_labels(self):
        host = next(h for h in self.fleet["hosts"] if h["platform"].startswith("linux"))
        static = config.render(host, SOURCE)
        spot = config.render({**host, "tier": "spot"}, SOURCE)
        self.assertEqual(spot["service"], static["service"])
        static_lines = static["worker.json5"].decode().splitlines()
        expected = [line.replace('["local"]', '["spot"]') if "worker_tier:" in line else line
                    for line in static_lines if not line.strip().startswith("local_only:")]
        self.assertEqual(spot["worker.json5"].decode().splitlines(), expected)

    def test_render_refuses_unknown_tiers_and_spot_macs(self):
        linux = next(h for h in self.fleet["hosts"] if h["platform"].startswith("linux"))
        mac = next(h for h in self.fleet["hosts"] if h["platform"].startswith("darwin"))
        for host in (linux, mac):
            for tier in ("Spot", "", None):
                with self.subTest(host=host["name"], tier=tier):
                    with self.assertRaisesRegex(ValueError, "unknown worker tier"):
                        config.render({**host, "tier": tier}, SOURCE)
        with self.assertRaisesRegex(ValueError, "only a Linux worker"):
            config.render({**mac, "tier": "spot"}, SOURCE)

    def test_spot_render_fails_when_a_template_tier_line_is_missing_or_repeated(self):
        template = (SOURCE / "headcrash-worker/worker.json5").read_text()
        host = next(h for h in self.fleet["hosts"] if h["platform"].startswith("linux"))
        source = self.root / "drifted"
        (source / "headcrash-worker").mkdir(parents=True)
        for label in ("worker_tier:", "local_only:"):
            line = next(
                line for line in template.splitlines(keepends=True) if line.strip().startswith(label))
            for name, drifted in (("missing", template.replace(line, "")),
                                  ("repeated", template.replace(line, line * 2))):
                with self.subTest(label=label, drift=name):
                    (source / "headcrash-worker/worker.json5").write_text(drifted)
                    with self.assertRaisesRegex(ValueError, "once each"):
                        config.render({**host, "tier": "spot"}, source)

    def test_hosts_declare_hub_host_and_compression_and_preflight_prints_config_diff(self):
        headcrash = next(h for h in self.fleet["hosts"] if h["name"] == "headcrash")
        empiricist = next(h for h in self.fleet["hosts"] if h["name"] == "empiricist")
        self.assertIn(b"127.0.0.1", config.render(headcrash, SOURCE)["worker.json5"])
        self.assertIn(b"experimental_remote_cache_compression: false",
                      config.render(headcrash, SOURCE)["worker.json5"])
        self.assertIn(b"rbe.local", config.render(empiricist, SOURCE)["worker.json5"])
        self.assertIn(b"experimental_remote_cache_compression: true",
                      config.render(empiricist, SOURCE)["worker.json5"])
        custom = copy.deepcopy(empiricist)
        custom["hub_host"] = "hub.custom.lan"
        custom["remote_cache_compression"] = False
        rendered = config.render(custom, SOURCE)["worker.json5"]
        self.assertIn(b"hub.custom.lan", rendered)
        self.assertIn(b"experimental_remote_cache_compression: false", rendered)

        instance = self.transaction()
        plist = plistlib.loads(instance.service.read_bytes())
        plist["EnvironmentVariables"]["NL_HUB_CLIENT_ADDRESS"] = "old-hub.local:50051"
        instance.service.write_bytes(plistlib.dumps(plist))
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            instance.preflight()
        output = stdout.getvalue()
        self.assertIn("preflight config diff on anaplian (service)", output)
        self.assertIn("-old-hub.local:50051", output.replace("\t", "").replace("<string>", "").replace("</string>", ""))
        self.assertIn("+rbe.local:50051", output.replace("\t", "").replace("<string>", "").replace("</string>", ""))

    def test_recovery_uses_previous_release_probe_and_controller_accepts_release_override(self):
        instance = self.transaction()
        host = instance.host
        rel_a = self.staged_release(host, "1-" + "a" * 40, "version-a")
        rel_b = self.staged_release(host, "2-" + "b" * 40, "version-b")

        def make_inst(rel):
            inst = install.Installation(rel, host, "ABCDE12345", instance.scheduler)
            inst.signature = Mock()
            inst.stop = Mock()
            inst.start = Mock()
            inst._service_active = Mock(return_value=True)
            inst._ensure_logger_started = Mock()
            return inst

        make_inst(rel_a).deploy()
        instance.scheduler.healthy.reset_mock()
        instance.scheduler.healthy.side_effect = [RuntimeError("b broken"), "restored-a"]
        with self.assertRaises(install.RestoredAfterFailure):
            make_inst(rel_b).deploy()
        # First healthy() checked candidate B with B's probe; recovery checked A with A's probe.
        self.assertEqual(instance.scheduler.healthy.call_args_list[0].args[1], rel_b / "release-probe")
        self.assertEqual(instance.scheduler.healthy.call_args_list[1].args[1], rel_a / "release-probe")

        # Controller honors --release override while pending.json exists.
        state = self.root / "pending.json"
        pending_rel = Path(self.fleet["hosts"][0]["home"]) / ("nativelink/releases/2-" + "b" * 40)
        good_rel = Path(self.fleet["hosts"][0]["home"]) / ("nativelink/releases/1-" + "a" * 40)
        install.save(state, {"host": self.fleet["hosts"][0]["name"], "release": str(pending_rel)})
        transport = Mock()
        args = types.SimpleNamespace(host=None, release=str(good_rel), team="ABCDE12345")
        controller.rollback_host(self.fleet, args, transport, state)
        transport.install.assert_called_once_with(
            self.fleet["hosts"][0], "recover_pending", good_rel, "ABCDE12345",
            pending_release=pending_rel)
        self.assertFalse(state.exists())

    def test_unsigned_mac_baseline_deploys_signed_release_with_bootstrap_target_and_retires_it(self):
        instance = self.transaction()
        host = instance.host
        (instance.root / "nativelink").write_text("unsigned-baseline")
        unsigned_digest = bundle.digest(instance.root / "nativelink")
        rel_a = self.staged_release(host, "1-" + "a" * 40, "signed-a")

        def verify_signed_only(binary):
            if Path(binary).read_text() == "unsigned-baseline":
                raise subprocess.CalledProcessError(1, "verify-tool")

        pending_states = []
        def healthy_check(*_args):
            pending_states.append(json.loads(instance.state_path.read_text()))
            return "new-id"

        inst = install.Installation(rel_a, host, "ABCDE12345", instance.scheduler)
        inst.signature = Mock(side_effect=verify_signed_only)
        inst.stop = Mock()
        inst.start = Mock()
        inst._service_active = Mock(return_value=True)
        instance.scheduler.healthy.side_effect = healthy_check

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            inst.deploy()

        self.assertIn("BOOTSTRAP:", stderr.getvalue())
        self.assertEqual((instance.root / "nativelink").read_text(), "signed-a")
        self.assertEqual(len(pending_states), 1)
        pending = pending_states[0]["pending"]
        self.assertTrue(pending["bootstrap"])
        self.assertEqual(pending["files"]["nativelink"], unsigned_digest)
        self.assertNotIn("baseline_binary", pending)
        self.assertNotIn("bootstrap_target", pending_states[0])

        saved = json.loads(instance.state_path.read_text())
        self.assertTrue(saved["signed_baseline"])
        self.assertIsNone(saved["previous"])
        self.assertIsNone(saved["previous_release"])
        self.assertFalse(Path(pending["directory"]).exists())

        with self.assertRaisesRegex(RuntimeError, "No previous installation recorded"):
            inst.rollback()

        (instance.root / "nativelink").write_text("unsigned-baseline")
        inst_after = install.Installation(rel_a, host, "ABCDE12345", instance.scheduler)
        inst_after.signature = Mock(side_effect=verify_signed_only)
        with self.assertRaises(subprocess.CalledProcessError):
            inst_after.preflight()

    def test_unsigned_mac_baseline_failed_health_check_restores_by_checksum_and_records_loudly(self):
        instance = self.transaction()
        host = instance.host
        (instance.root / "nativelink").write_text("unsigned-baseline")
        unsigned_digest = bundle.digest(instance.root / "nativelink")
        old_service = instance.service.read_bytes()
        rel_a = self.staged_release(host, "1-" + "a" * 40, "signed-a")

        def verify_signed_only(binary):
            if Path(binary).read_text() != "signed-a":
                raise subprocess.CalledProcessError(1, "verify-tool")

        inst = install.Installation(rel_a, host, "ABCDE12345", instance.scheduler)
        inst.signature = Mock(side_effect=verify_signed_only)
        inst.stop = Mock()
        inst.start = Mock()
        inst._service_active = Mock(return_value=True)
        instance.scheduler.healthy.side_effect = [RuntimeError("probe failed"), "restored-unsigned"]

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaisesRegex(install.RestoredAfterFailure, "probe failed"):
                inst.deploy()

        self.assertIn("ONE-TIME BOOTSTRAP ROLLBACK", stderr.getvalue())
        self.assertEqual((instance.root / "nativelink").read_text(), "unsigned-baseline")
        self.assertEqual(instance.service.read_bytes(), old_service)
        saved = json.loads(instance.state_path.read_text())
        self.assertNotIn("pending", saved)
        self.assertFalse(saved.get("signed_baseline", False))
        self.assertEqual(saved["bootstrap_rollback"]["nativelink_sha256"], unsigned_digest)
        self.assertIn("one-time bootstrap rollback", saved["bootstrap_rollback"]["warning"])

        # Tampered bootstrap snapshot is rejected by checksum even without signature check.
        snap = saved["owned_snapshots"][0]
        (Path(snap["directory"]) / "nativelink").write_text("tampered-unsigned")
        with self.assertRaisesRegex(RuntimeError, "checksum mismatch"):
            inst.check_snapshot(snap, allow_bootstrap=True)

        # Unsigned new release is never accepted, even on a bootstrap host.
        rel_bad = self.staged_release(host, "2-" + "b" * 40, "unsigned-candidate")
        inst_bad = install.Installation(rel_bad, host, "ABCDE12345", instance.scheduler)
        inst_bad.signature = Mock(side_effect=verify_signed_only)
        inst_bad.stop = Mock()
        with self.assertRaises(subprocess.CalledProcessError):
            inst_bad.deploy()
        inst_bad.stop.assert_not_called()

    def test_after_healthy_signed_deploy_subsequent_rollback_requires_signed_binary(self):
        instance = self.transaction()
        host = instance.host
        (instance.root / "nativelink").write_text("unsigned-baseline")
        rel_a = self.staged_release(host, "1-" + "a" * 40, "signed-a")
        rel_b = self.staged_release(host, "2-" + "b" * 40, "signed-b")

        def verify_signed_only(binary):
            if Path(binary).read_text() not in ("signed-a", "signed-b"):
                raise subprocess.CalledProcessError(1, "verify-tool")

        def make_inst(rel):
            inst = install.Installation(rel, host, "ABCDE12345", instance.scheduler)
            inst.signature = Mock(side_effect=verify_signed_only)
            inst.stop = Mock()
            inst.start = Mock()
            inst._service_active = Mock(return_value=True)
            inst._ensure_logger_started = Mock()
            return inst

        make_inst(rel_a).deploy()
        make_inst(rel_b).deploy()

        inst_rb = make_inst(rel_b)
        inst_rb.rollback()
        self.assertEqual((instance.root / "nativelink").read_text(), "signed-a")

        # Tampering with previous snapshot's signature (or replacing with unsigned) fails rollback
        # at the signature verifier even when the checksum matches and bootstrap is unset.
        saved = json.loads(instance.state_path.read_text())
        snap_a = Path(saved["previous"]["directory"])
        (snap_a / "nativelink").write_text("unsigned-replacement")
        saved["previous"]["files"]["nativelink"] = bundle.digest(snap_a / "nativelink")
        install.save(instance.state_path, saved)
        with self.assertRaises(subprocess.CalledProcessError):
            make_inst(rel_b).rollback()

        # Forging the bootstrap flag on a post-bootstrap snapshot is also rejected.
        saved["previous"]["bootstrap"] = True
        install.save(instance.state_path, saved)
        with self.assertRaisesRegex(RuntimeError, "Bootstrap rollback to unsigned baseline is not permitted"):
            make_inst(rel_b).rollback()

    def test_recover_pending_clears_committed_bootstrap_deploy_without_rolling_back(self):
        instance = self.transaction()
        host = instance.host
        (instance.root / "nativelink").write_text("unsigned-baseline")
        rel_a = self.staged_release(host, "1-" + "a" * 40, "signed-a")

        def verify_signed_only(binary):
            if Path(binary).read_text() != "signed-a":
                raise subprocess.CalledProcessError(1, "verify-tool")

        def make_inst(rel, pending_release=None):
            inst = install.Installation(
                rel, host, "ABCDE12345", instance.scheduler, pending_release=pending_release
            )
            inst.signature = Mock(side_effect=verify_signed_only)
            inst.stop = Mock()
            inst.start = Mock()
            inst._service_active = Mock(return_value=True)
            inst._ensure_logger_started = Mock()
            return inst

        make_inst(rel_a).deploy()
        instance.scheduler.healthy.reset_mock()

        stderr = io.StringIO()
        inst_rec = make_inst(rel_a, pending_release=rel_a)
        with contextlib.redirect_stderr(stderr):
            inst_rec.recover_pending()
        self.assertIn("committed bootstrap release", stderr.getvalue())
        self.assertEqual((instance.root / "nativelink").read_text(), "signed-a")
        inst_rec.stop.assert_not_called()
        inst_rec.start.assert_not_called()
        instance.scheduler.healthy.assert_called_once_with(
            host, rel_a / "release-probe", "", expected_slots=host["slots"])

        # Explicit rollback still fails because the bootstrap snapshot was retired.
        with self.assertRaisesRegex(RuntimeError, "No previous installation recorded"):
            make_inst(rel_a).rollback()

        # Tampering with the installed binary fails committed bootstrap recovery.
        (instance.root / "nativelink").write_text("unsigned-tampered")
        with self.assertRaises(subprocess.CalledProcessError):
            make_inst(rel_a, pending_release=rel_a).recover_pending()

    def test_recover_pending_restores_interrupted_bootstrap_deploy_with_pending_set(self):
        instance = self.transaction()
        host = instance.host
        (instance.root / "nativelink").write_text("unsigned-baseline")
        unsigned_digest = bundle.digest(instance.root / "nativelink")
        rel_a = self.staged_release(host, "1-" + "a" * 40, "signed-a")

        def verify_signed_only(binary):
            if Path(binary).read_text() != "signed-a":
                raise subprocess.CalledProcessError(1, "verify-tool")

        def make_inst(rel, pending_release=None):
            inst = install.Installation(
                rel, host, "ABCDE12345", instance.scheduler, pending_release=pending_release
            )
            inst.signature = Mock(side_effect=verify_signed_only)
            inst.stop = Mock()
            inst.start = Mock()
            inst._service_active = Mock(return_value=True)
            inst._ensure_logger_started = Mock()
            return inst

        inst_deploy = make_inst(rel_a)
        snap, _ = inst_deploy.snapshot(bootstrap=True)
        inst_deploy.state["pending"] = snap
        inst_deploy.state["pending_release"] = str(rel_a)
        install.save(inst_deploy.state_path, inst_deploy.state)
        (instance.root / "nativelink").write_text("partial-signed-a")

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            make_inst(rel_a, pending_release=rel_a).recover_pending()
        self.assertIn("ONE-TIME BOOTSTRAP ROLLBACK", stderr.getvalue())
        self.assertEqual((instance.root / "nativelink").read_text(), "unsigned-baseline")
        saved = json.loads(instance.state_path.read_text())
        self.assertNotIn("pending", saved)
        self.assertFalse(saved.get("signed_baseline", False))
        self.assertEqual(saved["bootstrap_rollback"]["nativelink_sha256"], unsigned_digest)
        self.assertEqual(saved["bootstrap_rollback"]["files"]["nativelink"], unsigned_digest)

    def test_recover_pending_verifies_bootstrap_rollback_checksums_and_retry_preserves_record(self):
        instance = self.transaction()
        host = instance.host
        (instance.root / "nativelink").write_text("unsigned-baseline")
        rel_a = self.staged_release(host, "1-" + "a" * 40, "signed-a")

        def verify_signed_only(binary):
            if Path(binary).read_text() != "signed-a":
                raise subprocess.CalledProcessError(1, "verify-tool")

        def make_inst(rel, pending_release=None):
            inst = install.Installation(
                rel, host, "ABCDE12345", instance.scheduler, pending_release=pending_release
            )
            inst.signature = Mock(side_effect=verify_signed_only)
            inst.stop = Mock()
            inst.start = Mock()
            inst._service_active = Mock(return_value=True)
            inst._ensure_logger_started = Mock()
            return inst

        # Before any snapshot or bootstrap_rollback exists, recover_pending accepts the unsigned baseline.
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            make_inst(rel_a, pending_release=rel_a).recover_pending()
        self.assertIn("before snapshot creation", stderr.getvalue())

        # After an automatic bootstrap restore, recover_pending verifies recorded checksums.
        instance.scheduler.healthy.side_effect = [RuntimeError("probe failed"), "restored-unsigned"]
        with self.assertRaises(install.RestoredAfterFailure):
            make_inst(rel_a).deploy()
        instance.scheduler.healthy.side_effect = None
        rollback_record = json.loads(instance.state_path.read_text())["bootstrap_rollback"]

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            make_inst(rel_a, pending_release=rel_a).recover_pending()
        self.assertIn("recorded bootstrap rollback checksums", stderr.getvalue())

        # Modifying the installed binary after bootstrap rollback fails recover_pending.
        (instance.root / "nativelink").write_text("tampered-after-rollback")
        with self.assertRaisesRegex(RuntimeError, "does not match recorded rollback checksum: nativelink"):
            make_inst(rel_a, pending_release=rel_a).recover_pending()

        # Restoring the exact baseline and retrying deploy succeeds and preserves bootstrap_rollback.
        (instance.root / "nativelink").write_text("unsigned-baseline")
        make_inst(rel_a).deploy()
        saved = json.loads(instance.state_path.read_text())
        self.assertTrue(saved["signed_baseline"])
        self.assertEqual(saved["bootstrap_rollback"], rollback_record)

    def test_run_surfaces_stderr_and_exit_status_on_failure(self):
        failed = subprocess.CompletedProcess(
            ("launchctl", "bootstrap", "gui/501", "/tmp/x.plist"),
            5,
            stdout="",
            stderr="Bootstrap failed: 5: Input/output error\n",
        )
        with patch.object(install.subprocess, "run", return_value=failed):
            with self.assertRaisesRegex(
                RuntimeError,
                r"launchctl bootstrap gui/501 /tmp/x\.plist failed \(exit 5\): "
                r"Bootstrap failed: 5: Input/output error",
            ):
                install.run("launchctl", "bootstrap", "gui/501", "/tmp/x.plist")

    def test_macos_stop_waits_for_launchd_teardown_and_handles_races(self):
        _, release = self.package()
        host = copy.deepcopy(self.fleet["hosts"][0])
        host["home"] = str(self.root / "stop-home")
        host["data"] = host["home"] + "/nativelink/v1.8"
        inst = install.Installation(release, host, "ABCDE12345", Mock())
        target = inst._macos_target()

        def cp(rc, stderr=""):
            return subprocess.CompletedProcess(("launchctl",), rc, stdout="", stderr=stderr)

        # Already unloaded: no bootout call.
        with patch.object(install.subprocess, "run", side_effect=[cp(113)]) as run_mock, \
                patch.object(install.time, "sleep"):
            inst.stop()
            self.assertEqual(len(run_mock.call_args_list), 1)

        # Loaded -> bootout 0 -> two polls still terminating (0) -> unloaded (113).
        seq = [cp(0), cp(0), cp(0), cp(0), cp(113)]
        with patch.object(install.subprocess, "run", side_effect=seq) as run_mock, \
                patch.object(install.time, "sleep") as sleep_mock:
            inst.stop()
            self.assertEqual(run_mock.call_args_list[1].args[0], ["launchctl", "bootout", target])
            self.assertEqual(sleep_mock.call_count, 2)

        # Race: loaded at initial print, exits before bootout (exit 3), next print is 113.
        with patch.object(install.subprocess, "run", side_effect=[cp(0), cp(3, "No such process"), cp(113)]), \
                patch.object(install.time, "sleep"):
            inst.stop()

        # EINPROGRESS (36): waits until print returns non-zero.
        with patch.object(install.subprocess, "run", side_effect=[cp(0), cp(36), cp(0), cp(113)]), \
                patch.object(install.time, "sleep"):
            inst.stop()

        # Genuine bootout error while job remains loaded fails immediately with stderr.
        with patch.object(install.subprocess, "run",
                          side_effect=[cp(0), cp(1, "Operation not permitted"), cp(0)]):
            with self.assertRaisesRegex(RuntimeError, "Operation not permitted"):
                inst.stop()

        # Wedged teardown times out loudly rather than proceeding to bootstrap.
        with patch.object(install, "LAUNCHD_STOP_ATTEMPTS", 3), \
                patch.object(install.subprocess, "run", return_value=cp(0)), \
                patch.object(install.time, "sleep"):
            with self.assertRaisesRegex(RuntimeError, "Timed out waiting for launchd to unload"):
                inst.stop()

    def test_macos_start_retries_exit_5_bootstrap_creates_logs_and_kickstarts(self):
        instance = self.transaction()
        # Use the real start() implementation rather than self.transaction()'s Mock.
        real_inst = install.Installation(
            instance.release, instance.host, "ABCDE12345", instance.scheduler
        )
        log_dir = Path(instance.host["home"]) / "Library/Logs/nativelink"
        self.assertFalse(log_dir.exists())
        domain = real_inst._macos_domain()
        target = real_inst._macos_target()

        def cp(rc, stderr=""):
            return subprocess.CompletedProcess(("launchctl",), rc, stdout="", stderr=stderr)

        # enable -> bootstrap exit 5 (stale job still visible -> bootout) ->
        # bootstrap exit 5 (print 113) -> bootstrap 0 -> kickstart 0 -> print 0.
        seq = [
            cp(0),
            cp(5, "Bootstrap failed: 5: Input/output error"),
            cp(0),
            cp(0),
            cp(5, "Bootstrap failed: 5: Input/output error"),
            cp(113),
            cp(0),
            cp(0),
            cp(0),
        ]
        with patch.object(install.subprocess, "run", side_effect=seq) as run_mock, \
                patch.object(install.time, "sleep") as sleep_mock:
            real_inst.start()
        self.assertTrue(log_dir.is_dir())
        self.assertEqual(sleep_mock.call_count, 2)
        cmds = [list(call.args[0]) for call in run_mock.call_args_list]
        self.assertEqual(cmds[0], ["launchctl", "enable", target])
        self.assertEqual(cmds[1], ["launchctl", "bootstrap", domain, str(real_inst.service)])
        self.assertEqual(cmds[-2], ["launchctl", "kickstart", target])
        self.assertEqual(cmds[-1], ["launchctl", "print", target])

        # Permanent exit 5 when gui/<uid> domain itself is absent reports missing GUI session.
        def missing_domain_runner(argv, **_kwargs):
            if argv[:2] == ["launchctl", "enable"]:
                return cp(1)
            if argv[:2] == ["launchctl", "bootstrap"]:
                return cp(5, "Bootstrap failed: 5: Input/output error")
            if argv == ["launchctl", "print", target]:
                return cp(113)
            if argv == ["launchctl", "print", domain]:
                return cp(113, "Could not find domain for uid 501")
            raise AssertionError(f"Unexpected command: {argv}")

        with patch.object(install, "LAUNCHD_BOOTSTRAP_ATTEMPTS", 3), \
                patch.object(install.subprocess, "run", side_effect=missing_domain_runner), \
                patch.object(install.time, "sleep"):
            with self.assertRaisesRegex(
                RuntimeError,
                r"Input/output error; domain gui/\d+ is unavailable.*Could not find domain",
            ):
                real_inst.start()

    def test_bootstrap_rollback_recovers_across_launchctl_exit_5_and_fences_if_unrecoverable(self):
        instance = self.transaction()
        host = instance.host
        (instance.root / "nativelink").write_text("unsigned-baseline")
        rel_a = self.staged_release(host, "1-" + "a" * 40, "signed-a")

        def verify_signed_only(binary):
            if Path(binary).read_text() != "signed-a":
                raise subprocess.CalledProcessError(1, "verify-tool")

        state = {"loaded": True, "teardown_polls": 0, "transient_eio": 0, "permanent_eio": False}

        def fake_launchctl(argv, **_kwargs):
            def cp(rc, stderr=""):
                return subprocess.CompletedProcess(argv, rc, stdout="", stderr=stderr)

            if str(argv[-1]).endswith(install.log_service.LABEL):
                return cp(113)
            cmd = argv[1]
            if cmd == "print":
                if argv[2] == f"gui/{os.getuid()}":
                    return cp(0)
                if state["teardown_polls"] > 0:
                    state["teardown_polls"] -= 1
                    if state["teardown_polls"] == 0:
                        state["loaded"] = False
                    return cp(0)
                return cp(0 if state["loaded"] else 113)
            if cmd == "bootout":
                if not state["loaded"]:
                    return cp(3, "No such process")
                # Simulate asynchronous launchd teardown still visible for 2 polls
                # and causing one transient exit-5 bootstrap response afterwards.
                state["teardown_polls"] = 2
                state["transient_eio"] = 1
                return cp(0)
            if cmd == "enable":
                return cp(0)
            if cmd == "bootstrap":
                if state["permanent_eio"] or state["loaded"]:
                    return cp(5, "Bootstrap failed: 5: Input/output error")
                if state["transient_eio"] > 0:
                    state["transient_eio"] -= 1
                    return cp(5, "Bootstrap failed: 5: Input/output error")
                state["loaded"] = True
                return cp(0)
            if cmd == "kickstart":
                return cp(0 if state["loaded"] else 113)
            raise AssertionError(f"Unexpected launchctl command: {argv}")

        inst = install.Installation(rel_a, host, "ABCDE12345", instance.scheduler)
        inst.signature = Mock(side_effect=verify_signed_only)
        instance.scheduler.healthy.side_effect = [
            RuntimeError("New worker did not register: anaplian"),
            "restored-unsigned",
        ]
        with patch.object(install.log_service, "start"), \
                patch.object(install.subprocess, "run", side_effect=fake_launchctl), \
                patch.object(install.time, "sleep"):
            with self.assertRaisesRegex(install.RestoredAfterFailure, "New worker did not register"):
                inst.deploy()

        self.assertTrue(state["loaded"])
        self.assertEqual((instance.root / "nativelink").read_text(), "unsigned-baseline")
        self.assertNotIn("pending", json.loads(instance.state_path.read_text()))

        # If bootstrap permanently fails with exit 5 during restore, pending fence stays set.
        def fail_on_restore(argv, **kwargs):
            if argv[1] == "bootstrap" and (instance.root / "nativelink").read_text() == "unsigned-baseline":
                state["permanent_eio"] = True
            return fake_launchctl(argv, **kwargs)

        inst_fail = install.Installation(rel_a, host, "ABCDE12345", instance.scheduler)
        inst_fail.signature = Mock(side_effect=verify_signed_only)
        instance.scheduler.healthy.side_effect = [
            RuntimeError("New worker did not register: anaplian"),
        ]
        with patch.object(install.log_service, "start"), \
                patch.object(install, "LAUNCHD_BOOTSTRAP_ATTEMPTS", 3), \
                patch.object(install.subprocess, "run", side_effect=fail_on_restore), \
                patch.object(install.time, "sleep"):
            with self.assertRaisesRegex(RuntimeError, "Bootstrap failed: 5: Input/output error") as ctx:
                inst_fail.deploy()
        self.assertNotIsInstance(ctx.exception, install.RestoredAfterFailure)
        self.assertFalse(state["loaded"])
        self.assertIn("pending", json.loads(instance.state_path.read_text()))

    def test_recover_pending_preserves_loaded_service_on_scheduler_errors(self):
        for mac in (True, False):
            instance = self.transaction() if mac else self.linux_transaction()
            if mac:
                del instance._service_active
            for error in (OSError("tunnel unavailable"), RuntimeError("slot drift")):
                with self.subTest(mac=mac, error=error):
                    instance.mac = mac
                    instance.active_binary = Mock(return_value=instance.root / "baseline")
                    instance.scheduler.worker.side_effect = error
                    instance.scheduler.healthy.side_effect = error
                    with patch.object(install.subprocess, "run", return_value=
                                      subprocess.CompletedProcess([], 0)) as runner:
                        with self.assertRaises(type(error)):
                            instance.recover_pending()
                    expected = (["launchctl", "print", instance._macos_target()] if mac else
                                ["systemctl", "--user", "is-active", "nativelink-worker.service"])
                    runner.assert_called_once_with(expected, capture_output=True)
                    instance.stop.assert_not_called()
                    instance.start.assert_not_called()
                    instance.scheduler.worker.assert_not_called()

    def test_recover_pending_starts_unloaded_verified_baseline(self):
        for mac in (True, False):
            instance = self.transaction() if mac else self.linux_transaction()
            if mac:
                del instance._service_active
            with self.subTest(mac=mac):
                instance.start.reset_mock()
                instance.scheduler.healthy.reset_mock()
                instance.mac = mac
                baseline = instance.root / "baseline"
                instance.active_binary = Mock(return_value=baseline)
                with patch.object(install.subprocess, "run", return_value=
                                  subprocess.CompletedProcess([], 3)):
                    instance.recover_pending()
                instance.stop.assert_not_called()
                instance.start.assert_called_once_with(expected_binary=baseline)
                instance.scheduler.healthy.assert_called_once()

    def test_linux_start_accepts_existing_baseline_path_only_during_recovery(self):
        instance = self.transaction()
        instance.mac = False
        baseline = instance.root / "baseline"
        instance.active_binary = Mock(return_value=baseline)
        with patch.object(install, "run") as runner:
            install.Installation.start(instance, expected_binary=baseline)
            self.assertEqual(runner.call_args_list[-1].args,
                             ("systemctl", "--user", "start", "nativelink-worker.service"))
            with self.assertRaisesRegex(RuntimeError, "Service override"):
                install.Installation.start(instance)

    def test_verify_launchdaemon_network_plan_classification_and_cleanup(self):
        script_path = SOURCE / "verify-launchdaemon-network.py"
        spec = importlib.util.spec_from_file_location("verify_launchdaemon_network", script_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        stage = self.root / "lnp-stage"
        home = self.root / "mac-home"
        (home / "nativelink").mkdir(parents=True)
        root_dir = self.root / "mac-root"
        steps = mod.plan(stage, "brianduff", 501, home, root=root_dir)
        self.assertEqual([c["name"] for c in steps["cases"]],
                         ["agent_user", "daemon_root", "daemon_user"])

        by_name = {c["name"]: c for c in steps["cases"]}
        self.assertEqual(by_name["agent_user"]["domain"], "gui/501")
        self.assertEqual(by_name["daemon_root"]["domain"], "system")
        self.assertEqual(by_name["daemon_user"]["domain"], "system")
        for case in steps["cases"]:
            self.assertNotEqual(case["label"], "com.brianduff.nativelink")
            self.assertEqual(case["job"]["ProgramArguments"][0], str(stage / "probe"))
            self.assertEqual(case["job"]["ProcessType"], "Interactive")
            self.assertNotIn("KeepAlive", case["job"])
        self.assertNotIn("UserName", by_name["agent_user"]["job"])
        self.assertNotIn("UserName", by_name["daemon_root"]["job"])
        self.assertEqual(by_name["daemon_user"]["job"]["UserName"], "brianduff")
        self.assertEqual(by_name["daemon_user"]["job"]["WorkingDirectory"], str(home / "nativelink"))

        ok_endpoints = [
            {"port": "50051", "ok": True, "errno": 0, "http_status": "HTTP/1.1 200 OK"},
            {"port": "50061", "ok": True, "errno": 0, "http_status": ""},
        ]
        blocked_endpoints = [
            {"port": "50051", "ok": False, "errno": errno.EHOSTUNREACH, "error": "No route to host"},
            {"port": "50061", "ok": False, "errno": errno.EHOSTUNREACH, "error": "No route to host"},
        ]

        confirmed = mod.classify_results({
            "agent_user": {"uid": 501, "euid": 501, "endpoints": blocked_endpoints},
            "daemon_root": {"uid": 0, "euid": 0, "endpoints": ok_endpoints},
            "daemon_user": {"uid": 501, "euid": 501, "endpoints": ok_endpoints},
        }, expected_uid=501)
        self.assertEqual(confirmed["verdict"], "PREMISE_CONFIRMED")

        false_user = mod.classify_results({
            "agent_user": {"uid": 501, "euid": 501, "endpoints": blocked_endpoints},
            "daemon_root": {"uid": 0, "euid": 0, "endpoints": ok_endpoints},
            "daemon_user": {"uid": 501, "euid": 501, "endpoints": blocked_endpoints},
        }, expected_uid=501)
        self.assertEqual(false_user["verdict"], "PREMISE_FALSE")
        self.assertIn("UserName", false_user["detail"])

        false_both = mod.classify_results({
            "agent_user": {"uid": 501, "euid": 501, "endpoints": blocked_endpoints},
            "daemon_root": {"uid": 0, "euid": 0, "endpoints": blocked_endpoints},
            "daemon_user": {"uid": 501, "euid": 501, "endpoints": blocked_endpoints},
        }, expected_uid=501)
        self.assertEqual(false_both["verdict"], "INCONCLUSIVE")

        unblocked = mod.classify_results({
            "agent_user": {"uid": 501, "euid": 501, "endpoints": ok_endpoints},
            "daemon_root": {"uid": 0, "euid": 0, "endpoints": ok_endpoints},
            "daemon_user": {"uid": 501, "euid": 501, "endpoints": ok_endpoints},
        }, expected_uid=501)
        self.assertEqual(unblocked["verdict"], "CONTROL_NOT_BLOCKED")

        # Cleanup removes all throwaway plists, boots out loaded targets, and deletes stage_dir.
        stage.mkdir(parents=True)
        for case in steps["cases"]:
            case["plist_path"].parent.mkdir(parents=True, exist_ok=True)
            case["plist_path"].write_text("plist")
        seen = []

        def fake_runner(argv, **_kwargs):
            seen.append(argv)
            # First print per target returns 0 (loaded), second returns 113 (unloaded).
            rc = 0 if seen.count(argv) == 1 and argv[1] == "print" else 113
            if argv[1] == "bootout":
                rc = 0
            return subprocess.CompletedProcess(argv, rc, stdout="", stderr="")

        mod.cleanup_plan(steps, runner=fake_runner, sleep=lambda _s: None)
        self.assertFalse(stage.exists())
        for case in steps["cases"]:
            self.assertFalse(case["plist_path"].exists())
            self.assertIn(["/bin/launchctl", "bootout", case["target"]], seen)

        already_gone = []

        def unloaded_runner(argv, **_kwargs):
            already_gone.append(argv)
            return subprocess.CompletedProcess(argv, 113, stdout="", stderr="")

        self.assertTrue(mod._bootout_and_wait(
            "system/com.brianduff.nativelink.lnp-probe-daemon-root",
            runner=unloaded_runner, sleep=lambda _s: None,
        ))
        self.assertEqual(already_gone, [[
            "/bin/launchctl", "print",
            "system/com.brianduff.nativelink.lnp-probe-daemon-root",
        ]])

        stuck = []

        def still_loaded(argv, **_kwargs):
            stuck.append(argv)
            return subprocess.CompletedProcess(argv, 0, stdout="", stderr="")

        self.assertFalse(mod._bootout_and_wait(
            "system/com.brianduff.nativelink.lnp-probe-daemon-user",
            runner=still_loaded, sleep=lambda _s: None,
        ))
        self.assertIn(["/bin/launchctl", "bootout",
                       "system/com.brianduff.nativelink.lnp-probe-daemon-user"], stuck)

        leftover_stage = self.root / "lnp-leftover"
        leftover_home = self.root / "mac-home-leftover"
        leftover_root = self.root / "mac-root-leftover"
        leftover_steps = mod.plan(
            leftover_stage, "brianduff", 501, leftover_home, root=leftover_root
        )
        leftover_stage.mkdir(parents=True)
        leftover_targets = []
        for case in leftover_steps["cases"]:
            case["plist_path"].parent.mkdir(parents=True, exist_ok=True)
            case["plist_path"].write_text("plist")
            leftover_targets.append(case["target"])
        with contextlib.redirect_stderr(io.StringIO()) as err:
            with self.assertRaisesRegex(
                    RuntimeError, "throwaway launchd jobs still loaded after cleanup"):
                mod.cleanup_plan(leftover_steps, runner=still_loaded, sleep=lambda _s: None)
        stderr = err.getvalue()
        self.assertFalse(leftover_stage.exists())
        for target in leftover_targets:
            self.assertIn(f"sudo launchctl bootout {target}", stderr)
        for case in leftover_steps["cases"]:
            self.assertFalse(case["plist_path"].exists())

        ssh_cmd = mod.emit_ssh_command("anaplian", hub_host="hub'custom",
                                       specs=("12345:tcp",), explicit_user="worker")
        remote = shlex.split(ssh_cmd)
        self.assertEqual(remote[:3], ["ssh", "-t", "anaplian"])
        embedded_py = remote[3].split('<< "PY"\n', 1)[1].removesuffix("\nPY")
        tree = ast.parse(embedded_py)
        # Load the transported source, then intercept only its hardware boundary.
        namespace = {}
        exec(compile(ast.Module(body=tree.body[:2], type_ignores=[]),
                     "<verify-ssh-command>", "exec"), namespace)
        embedded = namespace["namespace"]
        self.assertEqual(ast.literal_eval(tree.body[1].value.args[0].args[0]),
                         script_path.read_text())
        report = {"verdict": "INCONCLUSIVE", "detail": "root control failed"}
        verifier = Mock(return_value=report)
        embedded["run_verification"] = verifier
        with contextlib.redirect_stdout(io.StringIO()), self.assertRaises(SystemExit) as result:
            exec(compile(ast.Module(body=tree.body[2:], type_ignores=[]),
                         "<verify-ssh-command>", "exec"), namespace)
        self.assertEqual(result.exception.code, 1)
        verifier.assert_called_once_with(hub_host="hub'custom", specs=("12345:tcp",),
                                         explicit_user="worker")
        with patch.dict(os.environ, {}, clear=True), patch.object(os, "geteuid", return_value=0):
            with self.assertRaises(ValueError):
                embedded["resolve_target_user"](None)

    def _write_macho64(self, path, uuid_bytes=None):
        ncmds = 1 if uuid_bytes is not None else 0
        sizeofcmds = 24 if uuid_bytes is not None else 0
        header = struct.pack("<IIIIIIII", 0xFEEDFACF, 0x0100000C, 0, 2,
                             ncmds, sizeofcmds, 0, 0)
        body = b"" if uuid_bytes is None else struct.pack("<II", 0x1B, 24) + uuid_bytes
        Path(path).write_bytes(header + body)

    def _refresh_release_manifest(self, release):
        manifest = json.loads((release / "manifest.json").read_text())
        manifest["files"] = {name: bundle.digest(release / name) for name in manifest["files"]}
        (release / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")

    def test_preflight_rejects_signed_uuid_matching_unsigned_baseline(self):
        instance = self.transaction()
        shared = b"\x4c" * 16
        self._write_macho64(instance.release / "nativelink", shared)
        self._write_macho64(instance.root / "nativelink", shared)
        self._refresh_release_manifest(instance.release)

        def verify_signed_only(binary):
            if Path(binary) == instance.root / "nativelink":
                raise RuntimeError("ad-hoc")

        instance.signature = Mock(side_effect=verify_signed_only)
        self._uuid_patch.stop()
        try:
            with self.assertRaisesRegex(RuntimeError, "matches an unsigned"):
                instance.preflight()
        finally:
            self._uuid_patch.start()
        instance.stop.assert_not_called()

    def test_preflight_rejects_signed_binary_without_uuid(self):
        instance = self.transaction()
        self._write_macho64(instance.release / "nativelink", None)
        self._refresh_release_manifest(instance.release)
        self._uuid_patch.stop()
        try:
            with self.assertRaisesRegex(RuntimeError, "has no LC_UUID"):
                instance.preflight()
        finally:
            self._uuid_patch.start()

    def test_preflight_accepts_signed_uuid_distinct_from_unsigned_baseline(self):
        instance = self.transaction()
        self._write_macho64(instance.release / "nativelink", b"\x51" * 16)
        self._write_macho64(instance.root / "nativelink", b"\x52" * 16)
        self._refresh_release_manifest(instance.release)

        def verify_signed_only(binary):
            if Path(binary) == instance.root / "nativelink":
                raise RuntimeError("ad-hoc")

        instance.signature = Mock(side_effect=verify_signed_only)
        self._uuid_patch.stop()
        try:
            instance.preflight()
        finally:
            self._uuid_patch.start()
        instance.stop.assert_not_called()

    def test_run_verification_emits_verdict_when_cleanup_leaves_job_loaded(self):
        script_path = SOURCE / "verify-launchdaemon-network.py"
        spec = importlib.util.spec_from_file_location(
            "verify_launchdaemon_network_leftover", script_path
        )
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        home = self.root / "lnp-home-run"
        (home / "nativelink").mkdir(parents=True)
        ok_endpoints = [
            {"port": "50051", "ok": True, "errno": 0, "http_status": "HTTP/1.1 200 OK"},
            {"port": "50061", "ok": True, "errno": 0, "http_status": ""},
        ]
        blocked_endpoints = [
            {"port": "50051", "ok": False, "errno": errno.EHOSTUNREACH, "error": "No route to host"},
            {"port": "50061", "ok": False, "errno": errno.EHOSTUNREACH, "error": "No route to host"},
        ]
        case_results = {
            "agent_user": {"uid": 501, "euid": 501, "endpoints": blocked_endpoints},
            "daemon_root": {"uid": 0, "euid": 0, "endpoints": ok_endpoints},
            "daemon_user": {"uid": 501, "euid": 501, "endpoints": ok_endpoints},
        }

        def fake_compile(stage_dir, _identifier, **_kwargs):
            binary = Path(stage_dir) / "probe"
            binary.write_bytes(b"fake-probe")
            return binary

        def fake_run_case(case, _gid, **_kwargs):
            return case_results[case["name"]]

        def still_loaded(argv, **_kwargs):
            return subprocess.CompletedProcess(argv, 0, stdout="", stderr="")

        real_mkdtemp = tempfile.mkdtemp

        def fake_mkdtemp(prefix="nl-lnp-probe.", dir=None):
            return real_mkdtemp(prefix=prefix, dir=self.root)

        with patch.object(mod.platform, "system", return_value="Darwin"), \
             patch.object(mod.os, "geteuid", return_value=0), \
             patch.object(mod.os, "chown"), \
             patch.object(mod, "compile_probe", side_effect=fake_compile), \
             patch.object(mod.tempfile, "mkdtemp", side_effect=fake_mkdtemp), \
             patch.object(mod, "resolve_target_user",
                          return_value=("brianduff", 501, 20, home)), \
             patch.object(mod, "_run_case", side_effect=fake_run_case), \
             patch.object(mod.time, "sleep"), \
             patch.object(mod.subprocess, "run", side_effect=still_loaded):
            with contextlib.redirect_stdout(io.StringIO()) as out, \
                 contextlib.redirect_stderr(io.StringIO()) as err:
                code = mod.main([])
        stdout = out.getvalue()
        stderr = err.getvalue()
        self.assertEqual(code, 1)
        self.assertIn("VERDICT: PREMISE_CONFIRMED", stdout)
        report = json.loads(stdout.split("\nVERDICT:", 1)[0])
        self.assertEqual(report["verdict"], "PREMISE_CONFIRMED")
        self.assertTrue(report["leftover_targets"])
        for target in report["leftover_targets"]:
            self.assertIn(f"sudo launchctl bootout {target}", stderr)
            self.assertIn(
                f"throwaway launchd job still loaded after cleanup: {target}", stderr
            )

    def test_inventory_validates_previous_data_and_canary_hosts(self):
        for bad_prev in ("", "relative/path", "/Users/brianduff/../escape",
                         "/Volumes", "/Volumes/build-storage", 123):
            fleet = copy.deepcopy(self.fleet)
            fleet["hosts"][0]["previous_data"] = bad_prev
            with self.assertRaisesRegex(ValueError, "Invalid previous_data"):
                config.inventory(fleet)

        same_prev = copy.deepcopy(self.fleet)
        same_prev["hosts"][0]["previous_data"] = same_prev["hosts"][0]["data"]
        with self.assertRaisesRegex(ValueError, "matches data"):
            config.inventory(same_prev)

        for bad_data in ("/Volumes", "/Volumes/build-storage"):
            fleet = copy.deepcopy(self.fleet)
            fleet["hosts"][0]["data"] = bad_data
            with self.assertRaisesRegex(ValueError, "Invalid data"):
                config.inventory(fleet)

        for bad_canary in (
            [],
            "arbitrary",
            ["unknown-host"],
            ["arbitrary", "arbitrary"],
            ["horza"],
            [h["name"] for h in self.fleet["hosts"]],
        ):
            fleet = copy.deepcopy(self.fleet)
            fleet["canary_hosts"] = bad_canary
            with self.assertRaisesRegex(ValueError, "canary_hosts"):
                config.inventory(fleet)

    def _configure_external_volume_fixture(
        self,
        inst,
        volumes_root,
        *,
        mounted=True,
        distinct_dev=True,
        vol_container="disk7",
        int_container="disk3",
        fs_type="apfs",
        fs_name="APFS",
        fs_visible="APFS",
        case_sensitive=False,
        writable_volume=True,
    ):
        inst.volumes_root = volumes_root
        inst.internal_data_path = self.root / "InternalData"
        inst.internal_data_path.mkdir(exist_ok=True)
        real_stat_dev = inst._stat_dev

        def fake_is_mount(path):
            p = Path(path)
            return bool(mounted) and p.parent == volumes_root

        def fake_stat_dev(path):
            p = Path(path)
            if distinct_dev and (p == volumes_root / p.name or volumes_root in p.parents):
                if p != volumes_root:
                    return real_stat_dev(volumes_root) + 777
            return real_stat_dev(p)

        def fake_diskutil_info(path):
            p = Path(path)
            if p == inst.internal_data_path or p == volumes_root:
                return {
                    "MountPoint": str(p),
                    "FilesystemType": "apfs",
                    "FilesystemName": "APFS",
                    "FilesystemUserVisibleName": "APFS",
                    "APFSContainerReference": int_container,
                    "WritableVolume": True,
                }
            return {
                "MountPoint": str(p),
                "FilesystemType": fs_type,
                "FilesystemName": fs_name,
                "FilesystemUserVisibleName": fs_visible,
                "CaseSensitive": case_sensitive,
                "APFSContainerReference": vol_container,
                "WritableVolume": writable_volume,
            }

        inst._is_mount = fake_is_mount
        inst._stat_dev = fake_stat_dev
        inst._diskutil_info = fake_diskutil_info

    def test_external_macos_volume_fails_closed_when_missing_unmounted_internal_or_unwritable(self):
        base = self.transaction()
        base.deploy()
        volumes_root = self.root / "FakeVolumes"
        volumes_root.mkdir()
        ext_vol = volumes_root / "build-storage"
        new_data = str(ext_vol / "nativelink/v1.8")

        host = copy.deepcopy(base.host)
        host["previous_data"] = host["data"]
        host["data"] = new_data
        rel = self.staged_release(host, "2-" + "b" * 40, "candidate-ext")

        def make_inst(**kwargs):
            inst = install.Installation(rel, host, "ABCDE12345", base.scheduler)
            inst.signature = Mock()
            self._configure_external_volume_fixture(inst, volumes_root, **kwargs)
            return inst

        # 1. Missing external volume directory: fails closed and never creates it.
        missing = make_inst(mounted=False)
        with self.assertRaisesRegex(RuntimeError, "missing or not a directory"):
            missing.preflight()
        with self.assertRaisesRegex(RuntimeError, "missing or not a directory"):
            missing.verify_data_storage(new_data, prepare=True)
        self.assertFalse(ext_vol.exists())

        # 2. Symlink at /Volumes/build-storage: fails closed without creating subdirectories.
        decoy = self.root / "internal-decoy"
        decoy.mkdir()
        ext_vol.symlink_to(decoy, target_is_directory=True)
        symlink_inst = make_inst(mounted=True)
        with self.assertRaisesRegex(RuntimeError, "missing or not a directory"):
            symlink_inst.preflight()
        self.assertFalse((decoy / "nativelink").exists())
        ext_vol.unlink()

        # 3. Unmounted leftover stub directory on internal disk (ismount=False or shared st_dev).
        ext_vol.mkdir()
        for kwargs in ({"mounted": False, "distinct_dev": True},
                       {"mounted": True, "distinct_dev": False}):
            stub = make_inst(**kwargs)
            with self.assertRaisesRegex(RuntimeError, "not mounted"):
                stub.preflight()
            with self.assertRaisesRegex(RuntimeError, "not mounted"):
                stub.verify_data_storage(new_data, prepare=True)
            self.assertFalse((ext_vol / "nativelink").exists())

        # 4. Internal-container APFS sibling quota volume (same APFSContainerReference).
        sibling = make_inst(vol_container="disk3", int_container="disk3")
        with self.assertRaisesRegex(RuntimeError, "shares internal APFS container"):
            sibling.preflight()
        self.assertFalse((ext_vol / "nativelink").exists())

        # 5. Case-sensitive APFS or non-APFS filesystem.
        for kwargs in (
            {"fs_name": "Case-sensitive APFS", "case_sensitive": True},
            {"fs_visible": "APFS (Case-sensitive)"},
            {"fs_type": "exfat", "fs_name": "ExFAT"},
        ):
            bad_fs = make_inst(**kwargs)
            with self.assertRaisesRegex(RuntimeError, "case-insensitive APFS"):
                bad_fs.preflight()
            self.assertFalse((ext_vol / "nativelink").exists())

        # 6. Read-only or non-writable external volume.
        ro_meta = make_inst(writable_volume=False)
        with self.assertRaisesRegex(RuntimeError, "read-only"):
            ro_meta.preflight()

        if os.getuid() != 0:
            ext_vol.chmod(0o555)
            try:
                unwritable = make_inst()
                with self.assertRaisesRegex(RuntimeError, "not writable"):
                    unwritable.preflight()
                with self.assertRaisesRegex(RuntimeError, "not writable"):
                    unwritable.verify_data_storage(new_data, prepare=True)
                self.assertFalse((ext_vol / "nativelink").exists())
            finally:
                ext_vol.chmod(0o755)

    def test_planned_data_migration_updates_probe_and_restores_old_path_on_failure_or_rollback(self):
        base = self.transaction()
        old_data = base.host["data"]
        base.deploy()

        volumes_root = self.root / "FakeVolumes"
        ext_vol = volumes_root / "build-storage"
        ext_vol.mkdir(parents=True)
        ssd_vol = volumes_root / "ssd"
        new_data = str(ext_vol / "nativelink/v1.8")

        home = Path(base.host["home"])
        probe_cfg_path = home / ".local/lib/nativelink-volume/volume-health.json"
        probe_plist_path = home / f"Library/LaunchAgents/{install.VOLUME_PROBE_LABEL}.plist"
        probe_cfg_path.parent.mkdir(parents=True, exist_ok=True)
        probe_plist_path.parent.mkdir(parents=True, exist_ok=True)
        initial_probe_paths = [
            old_data,
            str(ssd_vol),
            str(ssd_vol / "bazel/disk_cache"),
            str(ssd_vol / "bazel/repo_cache"),
        ]
        install.save(probe_cfg_path, {"paths": initial_probe_paths, "port": 19111})
        probe_plist_path.write_bytes(plistlib.dumps({"Label": install.VOLUME_PROBE_LABEL}))

        host = copy.deepcopy(base.host)
        host["previous_data"] = old_data
        host["data"] = new_data
        rel = self.staged_release(host, "2-" + "b" * 40, "migrated")

        def make_migrating_inst():
            inst = install.Installation(rel, host, "ABCDE12345", base.scheduler)
            inst.signature = Mock()
            self._configure_external_volume_fixture(inst, volumes_root)
            inst._stop_macos_service = Mock()
            inst._start_macos_service = Mock()
            inst._check_volume_probe = Mock()
            inst._service_active = Mock(return_value=True)
            inst._ensure_logger_started = Mock()
            return inst

        # Preflight prints the planned data path update without creating directories yet.
        preview = make_migrating_inst()
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            preview.preflight()
        self.assertIn("preflight planned data path update on anaplian", stdout.getvalue())
        self.assertFalse(Path(new_data).exists())

        # Failed deploy (health check failure after start & probe sync) restores old NL_WORKER_DATA
        # AND restores volume-health.json back to initial_probe_paths.
        failing = make_migrating_inst()
        observed_mid_deploy_paths = []

        def fail_once(*_args, **_kwargs):
            if not observed_mid_deploy_paths:
                observed_mid_deploy_paths.append(
                    list(json.loads(probe_cfg_path.read_text())["paths"])
                )
                raise RuntimeError("post-migration probe failed")
            return "restored"

        base.scheduler.healthy.side_effect = fail_once
        with patch.object(install.log_service, "start"):
            with self.assertRaisesRegex(install.RestoredAfterFailure, "post-migration probe failed"):
                failing.deploy()
        base.scheduler.healthy.side_effect = None

        expected_migrated_probe_paths = sorted([
            str(ext_vol),
            new_data,
            str(ssd_vol),
            str(ssd_vol / "bazel/disk_cache"),
            str(ssd_vol / "bazel/repo_cache"),
        ])
        self.assertEqual(observed_mid_deploy_paths, [expected_migrated_probe_paths])
        live_env = plistlib.loads(base.service.read_bytes())["EnvironmentVariables"]
        self.assertEqual(live_env["NL_WORKER_DATA"], old_data)
        self.assertEqual(json.loads(probe_cfg_path.read_text())["paths"], sorted(initial_probe_paths))
        self.assertNotIn("pending", json.loads(base.state_path.read_text()))

        # Successful deploy migrates NL_WORKER_DATA, creates target dir, records old_data in
        # state["previous"]["data"], and updates volume-health.json.
        succeeding = make_migrating_inst()
        with patch.object(install.log_service, "start"):
            succeeding.deploy()
        self.assertTrue(Path(new_data).is_dir())
        live_env = plistlib.loads(base.service.read_bytes())["EnvironmentVariables"]
        self.assertEqual(live_env["NL_WORKER_DATA"], new_data)
        saved = json.loads(base.state_path.read_text())
        self.assertEqual(saved["previous"]["data"], old_data)
        self.assertEqual(
            json.loads(probe_cfg_path.read_text())["paths"],
            expected_migrated_probe_paths,
        )
        succeeding._check_volume_probe.assert_called_with([new_data, str(ext_vol)], 19111)

        # Once committed, hand-editing the live plist back to old_data is rejected as drift
        # even while previous_data remains declared in hosts.json.
        tampered = plistlib.loads(base.service.read_bytes())
        tampered["EnvironmentVariables"]["NL_WORKER_DATA"] = old_data
        base.service.write_bytes(plistlib.dumps(tampered))
        with self.assertRaisesRegex(RuntimeError, "drift"):
            make_migrating_inst().preflight()
        tampered["EnvironmentVariables"]["NL_WORKER_DATA"] = new_data
        base.service.write_bytes(plistlib.dumps(tampered))

        # Explicit rollback restores old_data in both the service plist and volume-health.json.
        rb = make_migrating_inst()
        with patch.object(install.log_service, "start"):
            rb.rollback()
        live_env = plistlib.loads(base.service.read_bytes())["EnvironmentVariables"]
        self.assertEqual(live_env["NL_WORKER_DATA"], old_data)
        self.assertEqual(json.loads(probe_cfg_path.read_text())["paths"], sorted(initial_probe_paths))

        # cleanup_store retains previous_data while declared, and safely retires external v*
        # stores only when the external volume is mounted.
        old_dir = Path(old_data)
        old_dir.mkdir(parents=True, exist_ok=True)
        (old_dir / "marker").write_text("keep")
        rb.cleanup_store(old_data)
        self.assertTrue((old_dir / "marker").exists())

        retired_ext = ext_vol / "nativelink/v-retired"
        retired_ext.mkdir(parents=True)
        (retired_ext / "blob").write_text("x")
        rb._is_mount = lambda _p: False
        rb.cleanup_store(str(retired_ext))
        self.assertTrue(retired_ext.exists())
        rb._is_mount = lambda p: Path(p) == ext_vol
        rb.cleanup_store(str(retired_ext))
        self.assertFalse(retired_ext.exists())

    def _volume_probe_fixture(self, *, install_probe=True):
        """An installation whose /check answer is `self.probe_health`."""
        root = self.root / "probe"
        volumes_root = root / "Volumes"
        new_data = str(volumes_root / "build-storage/nativelink/v1.8")
        old_data = str(root / "internal/v1.8")
        home = root / "home"
        config = home / ".local/lib/nativelink-volume/volume-health.json"
        plist = home / f"Library/LaunchAgents/{install.VOLUME_PROBE_LABEL}.plist"
        if install_probe:
            config.parent.mkdir(parents=True, exist_ok=True)
            plist.parent.mkdir(parents=True, exist_ok=True)
            install.save(config, {"paths": [old_data], "port": 19111})
            plist.write_bytes(plistlib.dumps({"Label": install.VOLUME_PROBE_LABEL}))
        inst = install.Installation.__new__(install.Installation)
        inst.mac = True
        inst.host = {"name": "anaplian", "home": str(home)}
        inst.volumes_root = volumes_root
        inst._macos_domain = Mock(return_value="gui/501")
        inst._stop_macos_service = Mock()
        inst._start_macos_service = Mock()
        return inst, old_data, new_data

    def _sync_with_health(self, inst, old, new, up, down, **kwargs):
        rows = ([{"path": p, "up": True, "kind": "ok"} for p in up]
                + [{"path": p, "up": False, "kind": "timeout"} for p in down])
        health = {"ok": not down, "fresh": True, "paths": rows}
        stderr = io.StringIO()
        with patch.object(install.urllib.request, "urlopen",
                          return_value=io.BytesIO(json.dumps(health).encode())), \
                contextlib.redirect_stderr(stderr):
            inst._sync_volume_probe(old, new, **kwargs)
        return stderr.getvalue()

    def test_volume_probe_judges_only_the_data_path_being_activated(self):
        inst, internal, external = self._volume_probe_fixture()
        volume = str(inst.volumes_root / "build-storage")
        cache = "/Volumes/ssd/bazel/disk_cache"

        warning = self._sync_with_health(
            inst, internal, external, [external, volume], [cache])
        self.assertIn(cache, warning)

        # Restoring the internal path succeeds although the abandoned drive times out.
        warning = self._sync_with_health(
            inst, external, internal, [internal], [external, volume], recovering=True)
        self.assertIn(external, warning)

        for up, down in (([volume], [external]), ([external], [volume])):
            with self.subTest(down=down):
                config = Path(inst.host["home"]) / ".local/lib/nativelink-volume/volume-health.json"
                install.save(config, {"paths": [internal], "port": 19111})
                with self.assertRaisesRegex(RuntimeError, "did not report"):
                    self._sync_with_health(inst, internal, external, up, down)

    def test_missing_volume_probe_blocks_external_activation_but_not_a_restore(self):
        inst, internal, external = self._volume_probe_fixture(install_probe=False)
        with self.assertRaisesRegex(RuntimeError, "volume-health.json.*install-volume-probe.py"):
            inst._sync_volume_probe(internal, external)
        for old, new in ((external, internal), (internal, external)):
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                inst._sync_volume_probe(old, new, recovering=True)
            self.assertIn("install-volume-probe.py", stderr.getvalue())
        inst._start_macos_service.assert_not_called()

    def test_unrecorded_release_accepts_previous_data_and_rejects_third_path(self):
        base = self.transaction()
        old_data = base.host["data"]
        volumes_root = self.root / "FakeVolumesUnrec"
        ext_vol = volumes_root / "build-storage"
        ext_vol.mkdir(parents=True)
        new_data = str(ext_vol / "nativelink/v1.8")

        host = copy.deepcopy(base.host)
        host["previous_data"] = old_data
        host["data"] = new_data
        rel = self.staged_release(host, "1-" + "f" * 40, "first-recorded")

        inst = install.Installation(rel, host, "ABCDE12345", base.scheduler)
        inst.signature = Mock()
        self._configure_external_volume_fixture(inst, volumes_root)
        # Empty release-state.json (no recorded release).
        inst.state = {}
        inst.preflight()

        # Live plist pointing at a third unapproved path fails preflight as drift.
        plist = plistlib.loads(base.service.read_bytes())
        plist["EnvironmentVariables"]["NL_WORKER_DATA"] = old_data + "-other"
        base.service.write_bytes(plistlib.dumps(plist))
        with self.assertRaisesRegex(RuntimeError, "drift"):
            inst.preflight()


if __name__ == "__main__":
    unittest.main()

