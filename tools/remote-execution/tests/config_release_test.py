"""Config-only selection and transactions, using isolated files and mocked services."""

import copy
import json
import os
from pathlib import Path
import shutil
import shlex
import sys
import subprocess
from unittest.mock import Mock, patch

import bundle
import config
import config_release
import controller
import install
import selection
import worker_policy


class ConfigReleaseMixin:
    def config_candidate(self, instance, slots=None):
        source = Path(config.__file__).parent.parent
        repo = source.parents[2]
        if not instance.state:
            # Use a proper installed release path, just like the controller.
            baseline = instance.root / "releases" / bundle.verify(instance.release)["version"]
            baseline.parent.mkdir(parents=True)
            shutil.move(instance.release, baseline)
            instance.release = baseline
            instance.deploy()
        host = copy.deepcopy(instance.host)
        host["slots"] = slots if slots is not None else host["slots"]
        version = "456-" + "f" * 40
        output = self.root / "config-artifacts"
        bundle.pack(repo, None, output, version, host["platform"], mode="config")
        payload = instance.root / "releases" / (version + "-config-input")
        archive = output / f"{host['platform']}.tar.gz"
        bundle.unpack(archive, bundle.digest(archive), payload)
        self.assertFalse((payload / "nativelink").exists())
        self.assertFalse((payload / "release-probe").exists())
        for name, data in config.render(host, source).items():
            (payload / "hosts" / host["name"] / name).write_bytes(data)
        manifest = bundle.verify(instance.release)
        candidate_manifest = json.loads((payload / "manifest.json").read_text())
        candidate_manifest["files"] = {
            name: bundle.digest(payload / name) for name in candidate_manifest["files"]}
        (payload / "manifest.json").write_text(json.dumps(candidate_manifest))
        candidate = install.Installation(payload, host, instance.team, instance.scheduler)
        candidate.signature = Mock()
        candidate.active_binary = Mock(return_value=candidate.root / "nativelink")
        candidate.stop = Mock()
        candidate.start = Mock()
        candidate._ensure_logger_started = Mock()
        candidate.verify_live_ram = Mock()
        candidate.verify_memory_limits = Mock()
        instance.scheduler.reset_mock()
        candidate.release = config_release.prepare(candidate)
        if candidate.release is None:
            self.assertFalse(payload.exists())
            return None
        prepared = bundle.verify(candidate.release)
        for name in ("nativelink", "release-probe", "LICENSE"):
            self.assertEqual(prepared["files"][name], manifest["files"][name])
        return candidate

    def test_non_shipping_files_do_not_force_a_binary_release(self):
        hosts = selection.PREFIX + "release/hosts.json"
        test = "tools/remote-execution/tests/release_test.py"
        docs = selection.PREFIX + "release/README.md"
        runbook = "tools/remote-execution/runbooks/ci-worker-runbook.md"
        self.assertEqual(selection.select([hosts, test, runbook]), "config")
        self.assertEqual(selection.select([hosts, docs]), "config")
        self.assertEqual(selection.select([test, docs]), "binary")
        self.assertEqual(selection.select([hosts, test, selection.PREFIX + "hub.json5"]), "binary")

    def test_hub_rendering_changes_select_binary_release(self):
        # config.py renders hub.env and validates the hub rollout.
        self.assertEqual(selection.select([selection.PREFIX + "release/config.py"]), "binary")

    def test_hub_inventory_changes_select_binary_release(self):
        # hub.env is rendered from worker membership, and only the binary pipeline offers a hub rollout.
        paths = [selection.INVENTORY]
        before = {"hosts": [{"name": "one", "slots": 1}]}
        for after, mode in (
                ({"hosts": [{"name": "one", "slots": 2}]}, "config"),
                ({"hosts": [{"name": "one", "slots": 1}, {"name": "two", "slots": 1}]}, "binary"),
                ({**before, "ephemeral_hosts": [{"name": "spot"}]}, "binary")):
            self.assertEqual(selection.select(paths, [json.dumps(before), json.dumps(after)]), mode)

    def test_slots_only_selects_config_and_only_changed_host(self):
        self.assertEqual(selection.select([selection.PREFIX + "release/hosts.json"]), "config")
        source = Path(config.__file__).parent.parent
        hosts = copy.deepcopy(self.fleet["hosts"])
        instances = {}
        for host in hosts:
            host["home"] = str(self.root / host["name"])
            release = self.root / "rendered" / host["name"]
            instance = install.Installation(release, host, "ABCDE12345", Mock())
            for name, data in config.render(host, source).items():
                path = instance.installed_path(name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(data)
            if host["name"] == "headcrash":
                host["slots"] += 1
            files = release / "hosts" / host["name"]
            files.mkdir(parents=True)
            for name, data in config.render(host, source).items():
                (files / name).write_bytes(data)
            instances[host["name"]] = instance
        transport = Mock()
        transport.config_changed.side_effect = lambda host, *_: not config_release.matches(instances[host["name"]])
        releases = {name: i.release for name, i in instances.items()}
        with patch.object(controller, "fleet_ready") as ready:
            controller.rollout(hosts, releases, transport, Mock(), "ABCDE12345",
                               self.root / "pending.json", mode="config")
        self.assertEqual([(c.args[0]["name"], c.args[1]) for c in transport.install.call_args_list],
                         [("headcrash", "preflight"), ("headcrash", "deploy")])
        self.assertTrue(all(c.args[1] == hosts for c in ready.call_args_list))
        # A binary recipe change still preflights and deploys the entire fleet.
        mode = selection.select([selection.PREFIX + "release/hosts.json",
                                 selection.PREFIX + "build-worker.sh"])
        self.assertEqual(mode, "binary")
        transport.reset_mock()
        with patch.object(controller, "fleet_ready"):
            controller.rollout(hosts, releases, transport, Mock(), "ABCDE12345",
                               self.root / "pending.json", mode=mode)
        transport.config_changed.assert_not_called()
        self.assertEqual(len(transport.install.call_args_list), len(hosts) * 2)

    def check_config_transaction(self, instance):
        candidate = self.config_candidate(instance, instance.host["slots"] + 1)
        binary = candidate.root / "nativelink"
        before = binary.stat()
        binary_version = instance.state["version"]
        candidate.deploy()
        self.assertEqual(binary.stat().st_ino, before.st_ino)
        self.assertEqual(binary.stat().st_mtime_ns, before.st_mtime_ns)
        self.assertEqual(candidate.state["binary_version"], binary_version)
        self.assertEqual(candidate.state["binary_sha256"], bundle.digest(binary))
        self.assertEqual(candidate.state["config_version"], bundle.verify(candidate.release)["version"])
        candidate.scheduler.drain.assert_called_once()
        candidate.start.assert_called_once()
        candidate.scheduler.healthy.assert_called_once_with(
            candidate.host, candidate.release / "release-probe", "old")
        self.assertTrue(config_release.matches(candidate))
        candidate.scheduler.reset_mock()
        candidate.stop.reset_mock()
        candidate.deploy()
        candidate.scheduler.drain.assert_not_called()
        candidate.stop.assert_not_called()
        candidate.rollback()
        self.assertEqual(candidate._live_slots(), instance.host["slots"])
        self.assertEqual(candidate.state["binary_version"], binary_version)
        self.assertEqual(candidate.state["config_version"], binary_version)

    def test_linux_config_preserves_binary_and_rollback_identity(self):
        self.check_config_transaction(self.linux_transaction())

    def test_mac_config_preserves_binary_and_rollback_identity(self):
        self.check_config_transaction(self.transaction())

    def test_config_failure_restores_previous_config_and_state(self):
        instance = self.linux_transaction()
        candidate = self.config_candidate(instance, instance.host["slots"] + 1)
        old_state = copy.deepcopy(candidate.state)
        candidate.scheduler.healthy.side_effect = [RuntimeError("probe failed"), None]
        with self.assertRaisesRegex(install.RestoredAfterFailure, "probe failed"):
            candidate.deploy()
        self.assertEqual(candidate._live_slots(), instance.host["slots"])
        for field in ("version", "binary_version", "binary_sha256", "config_version", "release"):
            self.assertEqual(candidate.state[field], old_state[field])
        self.assertNotIn("pending", candidate.state)
        self.assertEqual(candidate.scheduler.healthy.call_count, 2)

    def test_config_rejects_binary_drift_before_drain(self):
        candidate = self.config_candidate(self.linux_transaction(), 5)
        (candidate.root / "nativelink").write_text("unexpected binary")
        with self.assertRaisesRegex(RuntimeError, "binary changed"):
            candidate.deploy()
        candidate.scheduler.drain.assert_not_called()

    def test_unchanged_config_does_not_drain_or_restart(self):
        instance = self.linux_transaction()
        candidate = self.config_candidate(instance)
        self.assertIsNone(candidate)
        instance.scheduler.drain.assert_not_called()
        self.assertEqual(len(list((instance.root / "releases").iterdir())), 1)

    def test_config_requires_managed_baseline(self):
        instance = self.linux_transaction()
        with patch.object(config_release, "verify", return_value={"mode": "config", "files": {}}):
            with self.assertRaisesRegex(RuntimeError, "completed managed binary release"):
                config_release.prepare(instance)

    def test_config_preflight_failure_stops_before_any_drain(self):
        candidate = self.config_candidate(self.linux_transaction(), 5)
        candidate.signature.side_effect = RuntimeError("signature verification failed")
        with self.assertRaisesRegex(RuntimeError, "signature verification failed"):
            candidate.deploy()
        candidate.scheduler.drain.assert_not_called()
        candidate.stop.assert_not_called()

    def test_config_pipeline_keeps_gate_and_has_no_binary_build(self):
        repo = Path(config.__file__).parents[4]
        pipeline = (repo / ".buildkite/pipeline-nativelink-config-release.yml").read_text()
        self.assertIn('block: "Roll out NativeLink config', pipeline)
        self.assertIn('depends_on:\n      - "nativelink-approve"', pipeline)
        self.assertIn('nativelink-release.sh deploy config', pipeline)
        # The block above is the approval, so the deploy counts as a manual rollout.
        self.assertIn('NATIVELINK_WORKER_AUTO_ROLLOUT: "0"', pipeline)
        self.assertIn('concurrency_group: "mono-nativelink-workers"', pipeline)
        self.assertNotIn('nativelink-release.sh build', pipeline)

    def test_signature_diagnostics_do_not_pollute_config_prepare_json(self):
        instance = self.transaction()
        with patch.object(install.subprocess, "run") as run:
            install.Installation.signature(instance, instance.root / "nativelink")
        self.assertIs(run.call_args.kwargs["stdout"], sys.stderr)

    def test_config_rendered_file_change_without_slot_change_is_detected(self):
        instance = self.linux_transaction()
        candidate = self.config_candidate(instance, instance.host["slots"] + 1)
        candidate.deploy()
        self.assertTrue(config_release.matches(candidate))
        candidate.service.write_text(candidate.service.read_text() + "# local drift\n")
        self.assertFalse(config_release.matches(candidate))

    def test_config_retry_after_success_does_not_prepare_another_release(self):
        instance = self.linux_transaction()
        candidate = self.config_candidate(instance, instance.host["slots"] + 1)
        candidate.deploy()
        releases = set((instance.root / "releases").iterdir())
        self.assertIsNone(self.config_candidate(candidate))
        self.assertEqual(set((instance.root / "releases").iterdir()), releases)

    def test_config_prepare_accepts_legacy_state_without_split_versions(self):
        instance = self.linux_transaction()
        candidate = self.config_candidate(instance, instance.host["slots"] + 1)
        # Previously deployed binary releases only recorded version/release.
        for field in ("binary_version", "binary_sha256", "config_version"):
            instance.state.pop(field)
        install.save(instance.state_path, instance.state)
        retry = self.config_candidate(instance, candidate.host["slots"])
        retry.deploy()
        self.assertEqual(retry.state["binary_version"], instance.state["version"])

    def test_binary_after_config_updates_both_versions(self):
        instance = self.linux_transaction()
        candidate = self.config_candidate(instance, instance.host["slots"] + 1)
        candidate.deploy()
        next_release = self.staged_release(candidate.host, "789-" + "a" * 40, "new binary")
        candidate.release = next_release
        candidate.deploy()
        self.assertEqual(candidate.state["binary_version"], next_release.name)
        self.assertEqual(candidate.state["config_version"], next_release.name)
        self.assertEqual((candidate.root / "nativelink").read_text(), "new binary")

    def test_registry_growth_snapshots_absences_and_restores_old_snapshot(self):
        instance = self.linux_transaction()
        legacy, _ = instance.snapshot()
        extra = instance.root / "extra.conf"
        instance.managed["extra.conf"] = (extra, 0o644)
        files = instance.release / "hosts" / instance.host["name"]
        (files / "extra.conf").write_text("new extra setting")
        manifest_path = instance.release / "manifest.json"
        manifest = json.loads(manifest_path.read_text())
        manifest["files"][f"hosts/{instance.host['name']}/extra.conf"] = bundle.digest(files / "extra.conf")
        manifest_path.write_text(json.dumps(manifest))
        instance.deploy()
        self.assertEqual(extra.read_text(), "new extra setting")
        previous = instance.state["previous"]
        self.assertIn("extra.conf", previous["absent_files"])
        self.assertNotIn("extra.conf", previous["files"])
        instance.check_snapshot(previous)
        instance.check_snapshot(legacy)
        instance.rollback()
        self.assertFalse(extra.exists())
        extra.write_text("new extra setting")
        instance.recover(legacy)
        self.assertFalse(extra.exists())
        self.assertEqual((instance.root / "nativelink").read_text(), "previous")

    def test_mac_service_is_published_last_on_install_and_restore(self):
        instance = self.transaction()
        legacy, _ = instance.snapshot()
        with patch.object(install, "atomic", wraps=install.atomic) as write:
            instance.deploy()
            destinations = [call.args[0] for call in write.call_args_list
                            if call.args[0] != instance.state_path]
            self.assertEqual(destinations[-1], instance.service)
            for name in install.log_service.FILES:
                self.assertIn(instance.installed_path(name), destinations[:-1])
            write.reset_mock()
            instance.recover(legacy)
            self.assertEqual(write.call_args_list[-1].args[0], instance.service)

    def controller_artifacts(self, mode):
        source = Path(config.__file__).parent.parent
        version = "987-" + "a" * 40
        output = self.root / mode / version
        binaries = self.root / "controller-binaries"
        binaries.mkdir(exist_ok=True)
        for name in ("nativelink", "release-probe", "LICENSE"):
            (binaries / name).write_text(name)
        (binaries / "hub").mkdir(exist_ok=True)
        (binaries / "hub/nativelink").write_text("hub")
        for platform in {host["platform"] for host in self.fleet["hosts"]}:
            bundle.pack(source.parents[2], binaries if mode == "binary" else None,
                        output, version, platform, mode=mode)
        return output

    def controller_args(self, artifacts, mode):
        return ["deploy", "--mode", mode, "--artifacts", str(artifacts),
                "--identity", str(self.root / "identity"),
                "--known-hosts", str(self.root / "known-hosts"), "--team", "ABCDE12345"]

    def test_controller_main_stages_config_and_skips_unprepared_hosts(self):
        artifacts = self.controller_artifacts("config")
        transport = Mock()
        transport.stage.side_effect = lambda host, archive, version, bootstrap: (
            Path(host["home"]) / "nativelink/releases" / version)
        prepared = self.root / "prepared-config"
        transport.prepare_config.side_effect = lambda host, *_: (
            prepared if host["name"] == "headcrash" else None)
        transport.config_changed.return_value = True
        with patch.object(controller, "controller_state_dir", return_value=self.root), \
                patch.object(controller, "Scheduler"), \
                patch.object(controller, "Transport", return_value=transport), \
                patch.object(controller, "fleet_ready"):
            controller.main(self.controller_args(artifacts, "config"))
        transport.record_latest.assert_not_called()
        self.assertEqual(transport.stage.call_count, len(self.fleet["hosts"]))
        self.assertTrue(all(call.args[2] == artifacts.name + "-config-input"
                            for call in transport.stage.call_args_list))
        self.assertEqual(transport.prepare_config.call_count, len(self.fleet["hosts"]))
        self.assertEqual([(call.args[0]["name"], call.args[1], call.args[2])
                          for call in transport.install.call_args_list],
                         [("headcrash", "preflight", prepared), ("headcrash", "deploy", prepared)])
        transport.config_changed.assert_called_once()
        self.assertEqual(transport.config_changed.call_args.args[0]["name"], "headcrash")

    def test_controller_main_rejects_wrong_artifact_mode_in_both_directions(self):
        for artifact_mode, selected_mode in (("binary", "config"), ("config", "binary")):
            with self.subTest(artifact_mode=artifact_mode):
                artifacts = self.controller_artifacts(artifact_mode)
                with patch.object(controller, "controller_state_dir", return_value=self.root), \
                        patch.object(controller, "Scheduler"), patch.object(controller, "Transport") as transport:
                    with self.assertRaisesRegex(RuntimeError, "Artifact mode differs"):
                        controller.main(self.controller_args(artifacts, selected_mode))
                transport.return_value.stage.assert_not_called()

    def test_transport_parses_config_status_and_prepare_responses(self):
        transport = controller.Transport(self.root / "identity", self.root / "known-hosts")
        host = self.fleet["hosts"][0]
        release = self.root / "config-input"
        with patch.object(transport, "command") as command:
            for changed in (True, False):
                command.return_value.stdout = json.dumps({"changed": changed})
                self.assertIs(transport.config_changed(host, release, "ABCDE12345"), changed)
                self.assertEqual(command.call_args.args[1][3], "config_status")
                self.assertTrue(command.call_args.kwargs["capture"])
            for prepared in (str(self.root / "prepared"), None):
                command.return_value.stdout = json.dumps({"release": prepared})
                self.assertEqual(transport.prepare_config(host, release, "ABCDE12345"),
                                 Path(prepared) if prepared else None)
                self.assertEqual(command.call_args.args[1][3], "prepare_config")
                self.assertTrue(command.call_args.kwargs["capture"])

    def test_shell_deploy_config_packs_both_platforms_without_binaries(self):
        repo = Path(config.__file__).parents[4]
        checkout = self.root / "checkout"
        steps = checkout / ".buildkite/steps"
        steps.mkdir(parents=True)
        shutil.copy2(repo / ".buildkite/steps/nativelink-release.sh", steps)
        (steps / "boss-signing-env.sh").write_text('_read_secret() { echo fixture; }\n')
        commands = self.root / "commands"
        commands.mkdir()
        log = self.root / "shell-calls.jsonl"
        wrapped = self.root / "wrapped-command"
        record = (f"import json,sys; open({str(log)!r}, 'a').write("
                  "json.dumps(sys.argv[1:]) + '\\n')")
        stubs = {
            "git": "echo " + "a" * 40,
            "hostname": "echo headcrash",
            "buildkite-agent": "exit 99",
            # deploy re-enters the script through worker_policy.py; run that inner command.
            "python3": '[[ "$1" != */worker_policy.py ]] || '
                       f'{{ printf "%s\\n" "${{@:2}}" >{shlex.quote(str(wrapped))}; exec "${{@:2}}"; }}\n'
                       "exec " + shlex.join([sys.executable, "-c", record]) + ' "$@"',
        }
        for name, body in stubs.items():
            path = commands / name
            path.write_text("#!/bin/bash\n" + body + "\n")
            path.chmod(0o755)
        result = subprocess.run(["bash", str(steps / "nativelink-release.sh"), "deploy", "config"],
                                check=False, capture_output=True, text=True,
                       env={**os.environ, "TMPDIR": str(self.root),
                            "PATH": str(commands) + os.pathsep + os.environ["PATH"],
                            "BUILDKITE": "true", "BUILDKITE_BRANCH": "main", "BUILDKITE_PULL_REQUEST": "false",
                            "BUILDKITE_BUILD_CHECKOUT_PATH": str(checkout), "BUILDKITE_BUILD_NUMBER": "987"})
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        # The wrapper must recognise this command, or it would clear the failure stop.
        self.assertTrue(worker_policy.is_config_deploy(wrapped.read_text().splitlines()))
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        self.assertEqual(len(calls), 3)
        for call, platform in zip(calls[:2], ("darwin-arm64", "linux-x86_64")):
            self.assertEqual(call[:2], [str(checkout / "tools/remote-execution/nativelink/release/bundle.py"), "pack"])
            self.assertEqual(call[call.index("--mode") + 1], "config")
            self.assertEqual(call[call.index("--platform") + 1], platform)
            self.assertNotIn("--binaries", call)
        self.assertEqual(calls[2][1], "deploy")
        self.assertEqual(calls[2][calls[2].index("--mode") + 1], "config")
