"""Offline automatic-rollout selection, fencing and interruption behaviour."""

import contextlib
import fcntl
import io
import json
import os
import shlex
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

import controller
import hub_install
import worker_policy as policy

ROOT = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]


def version(number):
    return f"{number}-" + "a" * 40


def build(number, release=True):
    return {"number": number, "jobs": [{"step_key": "nativelink-build-linux"}] if release else []}


class WorkerPolicyTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def test_release_selection_skips_newer_build_even_before_it_passes(self):
        self.assertIn("newer", policy.skip_reason(version(2), [build(3)], [version(1)]))
        self.assertIsNone(policy.skip_reason(version(2), [build(3, False), build(2)], [version(1)]))
        with self.assertRaisesRegex(RuntimeError, "absent"):
            policy.skip_reason(version(2), [build(3, False)], [version(1)])

    def test_fleet_comparison_prevents_downgrade_and_allows_partial_retry(self):
        for installed in ([version(2), version(2)], [version(3), version(1)]):
            self.assertIsNotNone(policy.skip_reason(version(2), [build(2)], installed))
        self.assertIsNone(policy.skip_reason(version(2), [build(2)], [version(2), version(1)]))
        with self.assertRaises(ValueError):
            policy.skip_reason(version(2), [build(2)], ["unreadable-version"])

    def run_job(self, code, automatic=True):
        def runner(command, env):
            if code == policy.SKIPPED:
                Path(env["NATIVELINK_WORKER_SKIP_FILE"]).write_text("fixture skip")
            return subprocess.CompletedProcess(command, code)
        return policy.run(self.root, automatic, ["fixture"], runner=runner)

    def test_two_failures_stop_without_executing_a_third(self):
        self.assertEqual(self.run_job(42), 42)
        self.assertEqual(self.run_job(1), 1)
        runner = Mock()
        with self.assertRaisesRegex(RuntimeError, "clear-failures"):
            policy.run(self.root, True, ["fixture"], runner)
        runner.assert_not_called()
        self.assertEqual(self.run_job(0, automatic=False), 0)
        self.assertEqual(self.run_job(0), 0)

    def test_success_breaks_failure_streak_but_skip_does_not(self):
        self.run_job(1)
        self.run_job(0)
        self.run_job(1)
        self.assertEqual(self.run_job(policy.SKIPPED), 0)
        self.assertEqual(self.run_job(1), 1)
        with self.assertRaises(RuntimeError):
            self.run_job(0)

    def test_interruption_and_spawn_error_count_and_clear_preserves_pending_fence(self):
        for error in (KeyboardInterrupt(), OSError("launch failed")):
            with self.assertRaises(type(error)):
                policy.run(self.root, True, ["fixture"], Mock(side_effect=error))
        with self.assertRaises(RuntimeError):
            self.run_job(0)
        pending = self.root / "pending.json"
        pending.write_text('{"host":"fixture"}')
        with self.assertRaisesRegex(RuntimeError, "Recover"):
            policy.run(self.root, False, ["clear-failures"])
        self.assertEqual(json.loads(pending.read_text())["host"], "fixture")
        pending.unlink()
        self.assertEqual(policy.run(self.root, False, ["clear-failures"]), 0)
        self.assertEqual(self.run_job(0), 0)

    def test_concurrent_invocation_cannot_launch_or_clear(self):
        with (self.root / "automatic-workers.lock").open("a") as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            runner = Mock()
            for command in (["fixture"], ["clear-failures"]):
                with self.assertRaises(BlockingIOError):
                    policy.run(self.root, True, command, runner)
            runner.assert_not_called()

    def test_pipeline_auto_and_manual_keep_hub_bytes_and_worker_serialization(self):
        template = (ROOT / ".buildkite/pipeline-nativelink-release.yml").read_text()
        hub = template[template.index('  - block: "Roll out NativeLink hub'):]
        for mode in ("0", "1"):
            pipeline = policy.render_pipeline(template, mode)
            self.assertEqual(pipeline[pipeline.index('  - block: "Roll out NativeLink hub'):], hub)
            self.assertEqual('key: "nativelink-approve"' in pipeline, mode == "0")
            self.assertEqual('      - "nativelink-approve"' in pipeline, mode == "0")
            worker = pipeline.split('key: "nativelink-deploy"')[1].split('  - label:')[0]
            self.assertIn('concurrency: 1', worker)
            self.assertIn('concurrency_group: "mono-nativelink-workers"', worker)
            self.assertIn('"nativelink-build-linux"', worker)
            self.assertIn('"nativelink-build-darwin"', worker)
            self.assertIn('"nativelink-record-release"', worker)
            self.assertIn(f'NATIVELINK_WORKER_AUTO_ROLLOUT: "{mode}"', worker)
        with self.assertRaises(ValueError):
            policy.render_pipeline(template, "invalid")

    def test_controller_skips_before_staging_and_preserves_fences(self):
        transport = Mock()
        transport.release_builds.return_value = [build(2), build(3)]
        transport.installed_version.side_effect = OSError("obsolete builds must not contact workers")
        args = ["deploy", "--ci-policy", "--artifacts", str(self.root / version(2)),
                "--identity", "fixture", "--known-hosts", "fixture", "--team", "AAAAAAAAAA"]
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport)):
            output = io.StringIO()
            with contextlib.redirect_stdout(output), self.assertRaises(SystemExit) as result:
                controller.main(args)
            self.assertEqual(result.exception.code, policy.SKIPPED)
            self.assertIn("Skipping NativeLink worker rollout: newer", output.getvalue())
            transport.stage.assert_not_called()
            transport.install.assert_not_called()
            transport.installed_version.assert_not_called()
            (self.root / "pending.json").write_text('{}')
            with self.assertRaisesRegex(RuntimeError, "Recover pending host"):
                controller.main(args)

    def test_api_and_host_read_failures_are_not_skips(self):
        transport = Mock()
        transport.release_builds.side_effect = OSError("API unavailable")
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport)):
            with self.assertRaisesRegex(OSError, "API unavailable"):
                controller.main(["deploy", "--ci-policy", "--artifacts", str(self.root / version(2)),
                                 "--identity", "fixture", "--known-hosts", "fixture",
                                 "--team", "AAAAAAAAAA"])
            transport.stage.assert_not_called()

    def test_unrelated_exit_ten_is_a_failure_not_a_supersession(self):
        runner = Mock(return_value=subprocess.CompletedProcess([], policy.SKIPPED))
        self.assertEqual(policy.run(self.root, True, ["fixture"], runner), policy.SKIPPED)
        self.assertEqual(json.loads((self.root / "automatic-workers.json").read_text())["failures"], 1)

    def test_alert_sync_never_constructs_a_hub_deployment(self):
        release = self.root / "release"
        (release / "hub").mkdir(parents=True)
        (release / "hub/hub.json5").write_text('{}')
        cfg = {"host": "fixture", "home": str(self.root), "install_dir": str(self.root),
               "alerts_dest": str(self.root / "alerts.yaml")}
        runtime = Mock()
        with (patch.object(hub_install, "hub_config", return_value=cfg),
              patch.object(hub_install, "inventory", return_value={}),
              patch.object(hub_install.socket, "gethostname", return_value="fixture"),
              patch.object(hub_install.platform, "system", return_value="Linux"),
              patch.object(hub_install.Path, "home", return_value=self.root),
              patch.object(hub_install.os, "getuid", return_value=1000),
              patch.object(hub_install.signal, "signal"),
              patch.object(hub_install, "verify") as verify,
              patch.object(hub_install, "SystemdHubRuntime", return_value=runtime),
              patch.object(hub_install, "HubInstallation") as deployment):
            hub_install.main(["sync-alerts", str(release)])
            verify.assert_called_once_with(release.resolve())
            runtime.sync_alerts.assert_called_once_with(
                release.resolve() / "hub/nativelink-hub-alerts.yaml", cfg["alerts_dest"])
            deployment.assert_not_called()
            runtime.start.assert_not_called()
            runtime.stop.assert_not_called()
            runtime.sync_alerts.side_effect = RuntimeError("Grafana unavailable")
            with self.assertRaisesRegex(RuntimeError, "Grafana unavailable"):
                hub_install.main(["sync-alerts", str(release)])

    def test_snapshot_reuses_installed_reader_and_returns_only_selection_fields(self):
        reader = self.root / "buildkite-metrics/buildkite-builds-exporter.py"
        reader.parent.mkdir()
        reader.write_text(
            "def api(url):\n"
            "    assert url == 'https://api.buildkite.com/v2/organizations/flunge/pipelines/mono/builds?branch=main&per_page=100'\n"
            "    return [{'number': 3, 'env': {'private': 'not-returned'}, "
            "'jobs': [{'step_key': 'nativelink-build-linux', 'state': 'running'}]}]\n")
        real_run = subprocess.run
        def local_reader(args, **kwargs):
            self.assertEqual(args[0], "ssh")
            self.assertIn("StrictHostKeyChecking=yes", args)
            return real_run(shlex.split(args[-1]), **kwargs)
        with (patch.dict(os.environ, {"BUILDKITE_PIPELINE_SLUG": "mono",
                                      "BUILDKITE_ORGANIZATION_SLUG": "flunge"}),
              patch.object(controller.subprocess, "run", side_effect=local_reader)):
            result = controller.Transport("fixture-key", "fixture-hosts").release_builds(
                {"host": "fixture", "user": "fixture", "home": str(self.root)})
        self.assertEqual(result, [build(3)])

    def test_alert_staging_is_cleaned_on_success_and_failure(self):
        transport = controller.Transport("fixture", "fixture")
        cfg = {"host": "fixture", "user": "fixture", "install_dir": str(self.root)}
        with (patch.object(transport, "stage_hub") as stage,
              patch.object(transport, "hub_install") as sync,
              patch.object(transport, "command") as command):
            for error in (None, RuntimeError("alert sync failed")):
                sync.side_effect = error
                if error:
                    with self.assertRaisesRegex(RuntimeError, "alert sync failed"):
                        transport.sync_worker_alerts(cfg, Path("archive"), version(3), Path("bootstrap"))
                else:
                    transport.sync_worker_alerts(cfg, Path("archive"), version(3), Path("bootstrap"))
                destination = stage.call_args.kwargs["destination"].parent
                self.assertEqual(destination.parent, self.root / "release-incoming")
                self.assertTrue(destination.name.startswith("alerts-"))
                command.assert_called_with({"name": "fixture", "user": "fixture"},
                                           ["rm", "-rf", "--", destination])

    def test_release_metadata_step_fails_when_alert_provisioning_fails(self):
        transport = Mock()
        transport.sync_worker_alerts.side_effect = RuntimeError("Grafana unavailable")
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport),
              patch.object(controller, "_verify_linux_artifact", return_value=(
                  self.root / "archive", self.root, {"version": version(3)}, {}))):
            with self.assertRaisesRegex(RuntimeError, "Grafana unavailable"):
                controller.main(["record-release", "--artifacts", str(self.root / version(3)),
                                 "--identity", "fixture", "--known-hosts", "fixture"])
        transport.record_latest.assert_not_called()
        transport.install.assert_not_called()

    def test_alert_staging_does_not_share_hub_incoming_files(self):
        transport = controller.Transport("fixture", "fixture")
        cfg = {"host": "fixture", "user": "fixture", "install_dir": str(self.root)}
        archive = self.root / "fixture.tar.gz"
        archive.write_bytes(b"fixture archive")
        destination = self.root / "release-incoming/alerts-fixture/release"
        with (patch.object(transport, "command") as command,
              patch.object(transport, "copy") as copy):
            transport.stage_hub(cfg, archive, version(3), Path("bootstrap"), destination=destination)
        for call in copy.call_args_list:
            self.assertEqual(call.args[2].parent, destination.parent)
        self.assertEqual(command.call_args.args[1][-1], destination)
