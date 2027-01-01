"""Offline automatic-rollout selection, fencing and interruption behaviour."""

import contextlib
import fcntl
import io
import json
import os
import runpy
import shlex
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch

import controller
import hub_install
import worker_policy as policy

ROOT = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]


def version(number):
    return f"{number}-" + "a" * 40


class WorkerPolicyTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def failures(self):
        path = self.root / "automatic-workers.json"
        return json.loads(path.read_text())["failures"] if path.exists() else 0

    def test_older_or_partly_current_fleet_is_eligible(self):
        self.assertIsNone(policy.skip_reason(version(2), [version(1), version(1)]))
        self.assertIsNone(policy.skip_reason(version(2), [version(2), version(1)]))

    def test_whole_fleet_at_or_past_is_a_skip(self):
        for installed in ([version(2), version(2)], [version(3), version(3)], [version(3), version(4)]):
            self.assertIn("already at or past", policy.skip_reason(version(2), installed))

    def test_partial_newer_fleet_refuses_downgrade(self):
        for other in (1, 2):
            with self.assertRaisesRegex(RuntimeError, "refusing to downgrade"):
                policy.skip_reason(version(2), [version(3), version(other)])
        with self.assertRaises(ValueError):
            policy.skip_reason(version(2), ["unreadable-version"])
        with self.assertRaisesRegex(RuntimeError, "empty fleet"):
            policy.skip_reason(version(2), [])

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
        self.assertEqual(self.failures(), 1)
        self.assertEqual(self.run_job(policy.SKIPPED), 0)
        self.assertEqual(self.failures(), 1)
        self.assertEqual(self.run_job(policy.SKIPPED, automatic=False), policy.SKIPPED)
        self.assertEqual(self.failures(), 1)
        self.assertEqual(self.run_job(1, automatic=False), 1)
        self.assertEqual(self.failures(), 1)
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

    def deploy_args(self):
        return ["deploy", "--ci-policy", "--artifacts", str(self.root / version(2)),
                "--identity", "fixture", "--known-hosts", "fixture", "--team", "AAAAAAAAAA"]

    def run_ci_deploy(self, transport, automatic=True):
        auto = "1" if automatic else "0"
        marker = self.root / "skip-reason"
        marker.unlink(missing_ok=True)
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport),
              patch.dict(os.environ, {"NATIVELINK_WORKER_AUTO_ROLLOUT": auto,
                                     "NATIVELINK_WORKER_SKIP_FILE": str(marker)})):
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                try:
                    controller.main(self.deploy_args())
                except BaseException as error:
                    return error, output.getvalue()
            return None, output.getvalue()

    def test_controller_skips_before_staging_and_preserves_fences(self):
        transport = Mock()
        transport.installed_version.return_value = version(3)
        error, output = self.run_ci_deploy(transport)
        self.assertIsInstance(error, SystemExit)
        self.assertEqual(error.code, policy.SKIPPED)
        self.assertIn("Skipping NativeLink worker rollout: fleet is already at or past", output)
        transport.stage.assert_not_called()
        transport.install.assert_not_called()
        transport.installed_version.assert_called()
        (self.root / "pending.json").write_text('{}')
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport)):
            with self.assertRaisesRegex(RuntimeError, "Recover pending host"):
                controller.main(self.deploy_args())

    def test_controller_skip_and_downgrade_cover_automatic_and_approved(self):
        transport = Mock()
        for automatic in (True, False):
            transport.reset_mock()
            transport.installed_version.side_effect = None
            transport.installed_version.return_value = version(3)
            error, output = self.run_ci_deploy(transport, automatic=automatic)
            self.assertIsInstance(error, SystemExit)
            self.assertEqual(error.code, policy.SKIPPED)
            self.assertEqual((self.root / "skip-reason").read_text(),
                             "fleet is already at or past release 2")
            if automatic:
                self.assertIn("Skipping NativeLink worker rollout:", output)
                self.assertNotIn("Nothing was deployed:", output)
            else:
                self.assertIn("Nothing was deployed: fleet is already at or past", output)
                self.assertNotIn("Skipping NativeLink worker rollout:", output)
            transport.stage.assert_not_called()

            for other in (1, 2):
                transport.reset_mock()
                first = {"n": True}

                def mixed(_host):
                    if first["n"]:
                        first["n"] = False
                        return version(3)
                    return version(other)

                transport.installed_version.side_effect = mixed
                error, output = self.run_ci_deploy(transport, automatic=automatic)
                self.assertIsInstance(error, RuntimeError)
                self.assertIn("refusing to downgrade", str(error))
                transport.stage.assert_not_called()
                self.assertFalse((self.root / "skip-reason").exists())

    def test_controller_rolls_out_older_fleet_without_build_state_lookup(self):
        fleet = controller.inventory(Path(controller.__file__).with_name("hosts.json"))
        artifacts = self.root / version(2)
        artifacts.mkdir()
        for platform in {host["platform"] for host in fleet["hosts"]}:
            (artifacts / f"{platform}.tar.gz.sha256").write_text("fixture-checksum")
        for automatic in (True, False):
            with self.subTest(automatic=automatic):
                transport = Mock(spec=controller.Transport)
                transport.installed_version.return_value = version(1)
                transport.installed_slots.return_value = 1
                transport.stage.side_effect = lambda host, *_args: (
                    self.root / host["name"] / version(2))
                scheduler = Mock(spec=controller.Scheduler)
                scheduler.workers.return_value = [
                    {"platform_properties": {"worker-host": host["name"]}}
                    for host in fleet["hosts"]]
                scheduler.worker.return_value = {"is_paused": False, "is_draining": False}
                with (patch.object(controller, "inventory", return_value=fleet),
                      patch.object(controller, "unpack") as unpack,
                      patch.object(controller, "verify", side_effect=lambda root: {
                          "version": version(2), "platform": root.name}) as verify,
                      patch.object(controller, "Scheduler", return_value=scheduler),
                      patch("socket.create_connection", side_effect=AssertionError("network lookup")),
                      patch.object(subprocess, "run", side_effect=AssertionError("external command"))):
                    error, _output = self.run_ci_deploy(transport, automatic=automatic)
                self.assertIsNone(error)
                self.assertEqual(unpack.call_count, len({h["platform"] for h in fleet["hosts"]}))
                self.assertEqual(verify.call_count, unpack.call_count)
                self.assertEqual(transport.stage.call_count, len(fleet["hosts"]))
                for host in fleet["hosts"]:
                    release = self.root / host["name"] / version(2)
                    calls = [(args[0]["name"], *args[1:])
                             for args, _kwargs in transport.install.call_args_list]
                    self.assertIn((host["name"], "preflight", release, "AAAAAAAAAA"), calls)
                    self.assertIn((host["name"], "deploy", release, "AAAAAAAAAA"), calls)
                self.assertFalse((self.root / "pending.json").exists())
                self.assertFalse((self.root / "skip-reason").exists())

    def test_host_read_failures_are_not_skips(self):
        transport = Mock()
        transport.installed_version.side_effect = OSError("unreadable host state")
        error, _output = self.run_ci_deploy(transport)
        self.assertIsInstance(error, OSError)
        self.assertIn("unreadable host state", str(error))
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
              patch.object(hub_install, "verify", return_value={"version": version(3)}) as verify,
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

    def test_alert_sync_is_monotonic_and_coexists_with_held_hub_release_lock(self):
        release = self.root / "release"
        (release / "hub").mkdir(parents=True)
        (release / "hub/hub.json5").write_text('{}')
        cfg = {"host": "fixture", "home": str(self.root), "install_dir": str(self.root),
               "alerts_dest": str(self.root / "alerts.yaml")}
        runtime = Mock()
        runtime.sync_alerts.return_value = True
        with (self.root / ".hub-release.lock").open("a") as held_hub_lock:
            fcntl.flock(held_hub_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with (patch.object(hub_install, "hub_config", return_value=cfg),
                  patch.object(hub_install, "inventory", return_value={}),
                  patch.object(hub_install.socket, "gethostname", return_value="fixture"),
                  patch.object(hub_install.platform, "system", return_value="Linux"),
                  patch.object(hub_install.Path, "home", return_value=self.root),
                  patch.object(hub_install.os, "getuid", return_value=1000),
                  patch.object(hub_install.signal, "signal"),
                  patch.object(hub_install, "SystemdHubRuntime", return_value=runtime)):
                with patch.object(hub_install, "verify", return_value={"version": version(5)}):
                    hub_install.main(["sync-alerts", str(release)])
                self.assertEqual(runtime.sync_alerts.call_count, 1)
                self.assertEqual(
                    json.loads((self.root / "release-alerts-state.json").read_text())["build_number"],
                    5,
                )
                # Older out-of-order build must be skipped and must not downgrade alerts.
                with patch.object(hub_install, "verify", return_value={"version": version(4)}):
                    hub_install.main(["sync-alerts", str(release)])
                self.assertEqual(runtime.sync_alerts.call_count, 1)
                self.assertEqual(
                    json.loads((self.root / "release-alerts-state.json").read_text())["build_number"],
                    5,
                )
                # Failing newer build must not record itself as synced.
                runtime.sync_alerts.side_effect = RuntimeError("Grafana restart failed")
                with patch.object(hub_install, "verify", return_value={"version": version(6)}):
                    with self.assertRaisesRegex(RuntimeError, "Grafana restart failed"):
                        hub_install.main(["sync-alerts", str(release)])
                self.assertEqual(
                    json.loads((self.root / "release-alerts-state.json").read_text())["build_number"],
                    5,
                )

    def test_worker_deploy_waits_for_hub_fleet_lock_without_burning_failure(self):
        lock_file = (self.root / "fleet.lock").open("a")
        self.addCleanup(lock_file.close)
        fcntl.flock(lock_file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        released = threading.Event()

        def release_soon():
            time.sleep(0.05)
            fcntl.flock(lock_file, fcntl.LOCK_UN)
            released.set()

        holder = threading.Thread(target=release_soon)
        holder.start()
        try:
            def runner(command, env):
                self.assertTrue(released.is_set(), "runner started before fleet.lock was released")
                return subprocess.CompletedProcess(command, 0)

            self.assertEqual(policy.run(self.root, True, ["fixture"], runner=runner), 0)
        finally:
            holder.join()
        self.assertEqual(json.loads((self.root / "automatic-workers.json").read_text())["failures"], 0)

        # controller.main deploy --ci-policy also waits on fleet.lock instead of failing.
        fcntl.flock(lock_file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        released.clear()
        holder2 = threading.Thread(target=release_soon)
        holder2.start()
        try:
            transport = Mock()
            transport.installed_version.return_value = version(3)
            with (patch.object(controller, "controller_state_dir", return_value=self.root),
                  patch.object(controller, "Transport", return_value=transport)):
                with self.assertRaises(SystemExit) as result:
                    controller.main(["deploy", "--ci-policy", "--artifacts", str(self.root / version(2)),
                                     "--identity", "fixture", "--known-hosts", "fixture",
                                     "--team", "AAAAAAAAAA"])
                self.assertEqual(result.exception.code, policy.SKIPPED)
                self.assertTrue(released.is_set())
        finally:
            holder2.join()

    def test_installed_version_handles_imported_and_fails_closed(self):
        real_run = subprocess.run

        def local_ssh_subproc(args, **kwargs):
            self.assertEqual(args[0], "ssh")
            self.assertIn("StrictHostKeyChecking=yes", args)
            return real_run(shlex.split(args[-1]), **kwargs)

        def local_ssh(args, **kwargs):
            self.assertEqual(args[0], "ssh")
            self.assertIn("StrictHostKeyChecking=yes", args)
            cmd = shlex.split(args[-1])
            self.assertEqual(cmd[:2], ["python3", "-c"])
            buf = io.StringIO()
            old_argv = sys.argv
            sys.argv = ["-c", *cmd[3:]]
            try:
                with contextlib.redirect_stdout(buf):
                    exec(compile(cmd[2], "<remote-snippet>", "exec"), {})
            except SystemExit as exc:
                if exc.code not in (None, 0):
                    raise subprocess.CalledProcessError(int(exc.code), cmd) from exc
            except Exception as exc:
                raise subprocess.CalledProcessError(1, cmd) from exc
            finally:
                sys.argv = old_argv
            out = buf.getvalue()
            if not kwargs.get("text"):
                out = out.encode("utf-8")
            return subprocess.CompletedProcess(cmd, 0, stdout=out)

        transport = controller.Transport("fixture-key", "fixture-hosts")
        host = {"name": "fixture", "user": "fixture", "home": str(self.root)}
        nl_dir = self.root / "nativelink"

        with patch.object(controller.subprocess, "run", side_effect=local_ssh):
            # Missing nativelink directory fails closed.
            with self.assertRaises(subprocess.CalledProcessError):
                transport.installed_version(host)

            nl_dir.mkdir()
            # Absent release-state.json under existing nativelink dir -> imported (verified via real subprocess too).
            with patch.object(controller.subprocess, "run", side_effect=local_ssh_subproc):
                self.assertEqual(transport.installed_version(host), "imported")

            # Bootstrap-rollback state without version/release -> imported.
            state = nl_dir / "release-state.json"
            state.write_text(json.dumps({"owned_snapshots": [], "bootstrap_rollback": {"directory": "/tmp/s"}}))
            self.assertEqual(transport.installed_version(host), "imported")

            # Normal versioned state -> returns version.
            state.write_text(json.dumps({"version": version(7), "release": str(nl_dir / "releases" / version(7))}))
            self.assertEqual(transport.installed_version(host), version(7))

            # Release set without version -> fails closed.
            state.write_text(json.dumps({"release": str(nl_dir / "releases" / version(7))}))
            with self.assertRaises(subprocess.CalledProcessError):
                transport.installed_version(host)

            # Malformed version string -> fails closed.
            state.write_text(json.dumps({"version": "not-a-valid-version"}))
            with self.assertRaises(ValueError):
                transport.installed_version(host)

            # Corrupt JSON -> fails closed.
            state.write_text("{corrupt")
            with self.assertRaises(subprocess.CalledProcessError):
                transport.installed_version(host)

            # Symlink release-state.json -> fails closed.
            target = self.root / "target.json"
            target.write_text(json.dumps({"version": version(7)}))
            state.unlink()
            state.symlink_to(target)
            with self.assertRaises(subprocess.CalledProcessError):
                transport.installed_version(host)

            # Unreadable release-state.json -> fails closed.
            state.unlink()
            state.write_text(json.dumps({"version": version(7)}))
            state.chmod(0o000)
            try:
                if os.getuid() != 0:
                    with self.assertRaises(subprocess.CalledProcessError):
                        transport.installed_version(host)
            finally:
                state.chmod(0o644)

    def test_sync_worker_alerts_cleanup_failure_does_not_mask_primary_error(self):
        transport = controller.Transport("fixture", "fixture")
        cfg = {"host": "fixture", "user": "fixture", "install_dir": str(self.root)}
        with (patch.object(transport, "stage_hub"),
              patch.object(transport, "hub_install", side_effect=RuntimeError("primary sync error")),
              patch.object(transport, "command", side_effect=subprocess.CalledProcessError(255, "ssh"))):
            with self.assertRaisesRegex(RuntimeError, "primary sync error"):
                transport.sync_worker_alerts(cfg, Path("archive"), version(3), Path("bootstrap"))

    def test_cli_rejects_invalid_auto_rollout_values(self):
        self.assertFalse(policy.parse_auto_rollout("0"))
        self.assertTrue(policy.parse_auto_rollout("1"))
        script = str(ROOT / "tools/remote-execution/nativelink/release/worker_policy.py")
        for bad in ("", "true", "yes", "2"):
            with self.assertRaises(ValueError):
                policy.parse_auto_rollout(bad)
            with (patch.dict(os.environ, {"NATIVELINK_WORKER_AUTO_ROLLOUT": bad}),
                  patch.object(sys, "argv", [script, "clear-failures"])):
                with self.assertRaisesRegex(ValueError, "NATIVELINK_WORKER_AUTO_ROLLOUT must be 0 or 1"):
                    runpy.run_path(script, run_name="__main__")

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

    def test_canary_pipeline_stages_canary_before_remaining_fleet(self):
        template = (ROOT / ".buildkite/pipeline-nativelink-release.yml").read_text()
        hub = template[template.index('  - block: "Roll out NativeLink hub'):]
        for mode in ("0", "1"):
            pipeline = policy.render_pipeline(template, mode, canary_hosts=("arbitrary",))
            self.assertEqual(pipeline[pipeline.index('  - block: "Roll out NativeLink hub'):], hub)
            self.assertEqual('key: "nativelink-approve"' in pipeline, mode == "0")
            self.assertIn('key: "nativelink-canary-approve"', pipeline)
            self.assertIn('key: "nativelink-deploy-canary"', pipeline)
            self.assertIn('command: "bash .buildkite/steps/nativelink-release.sh deploy --hosts arbitrary"', pipeline)
            self.assertIn('key: "nativelink-remaining-approve"', pipeline)
            self.assertLess(
                pipeline.index('key: "nativelink-canary-approve"'),
                pipeline.index('key: "nativelink-deploy-canary"'),
            )
            self.assertLess(
                pipeline.index('key: "nativelink-deploy-canary"'),
                pipeline.index('key: "nativelink-remaining-approve"'),
            )
            self.assertLess(
                pipeline.index('key: "nativelink-remaining-approve"'),
                pipeline.index('key: "nativelink-deploy"'),
            )
            canary_worker = pipeline.split('key: "nativelink-deploy-canary"')[1].split('  - block:')[0]
            self.assertIn('concurrency: 1', canary_worker)
            self.assertIn('concurrency_group: "mono-nativelink-workers"', canary_worker)
            self.assertIn('NATIVELINK_WORKER_AUTO_ROLLOUT: "0"', canary_worker)
            remaining_worker = pipeline.split('key: "nativelink-deploy"')[1].split('  - label:')[0]
            self.assertIn('"nativelink-remaining-approve"', remaining_worker)
            self.assertIn('NATIVELINK_WORKER_AUTO_ROLLOUT: "0"', remaining_worker)

        # Partial --hosts deploy must not clear an existing automatic failure count.
        self.assertEqual(self.run_job(1), 1)
        self.assertEqual(self.failures(), 1)
        self.assertEqual(
            policy.run(
                self.root,
                False,
                ["fixture", "--hosts", "arbitrary"],
                runner=lambda cmd, env=None: subprocess.CompletedProcess(cmd, 0),
            ),
            0,
        )
        self.assertEqual(self.failures(), 1)
        self.assertEqual(self.run_job(0, automatic=False), 0)
        self.assertEqual(self.failures(), 0)

    def test_controller_staged_hosts_validates_full_fleet_and_deploys_subset_then_remainder(self):
        fleet = controller.inventory(Path(controller.__file__).with_name("hosts.json"))
        artifacts = self.root / version(2)
        artifacts.mkdir()
        for platform in {host["platform"] for host in fleet["hosts"]}:
            (artifacts / f"{platform}.tar.gz.sha256").write_text("fixture-checksum")

        for bad_args, msg in (
            (["rollback", "--hosts", "arbitrary", "--identity", "f", "--known-hosts", "f", "--team", "AAAAAAAAAA"],
             "applies only to deploy"),
            ([*self.deploy_args(), "--hosts", "no-such-host"], "Unknown host"),
            ([*self.deploy_args(), "--hosts", "arbitrary,arbitrary"], "Invalid --hosts"),
            ([*self.deploy_args(), "--hosts", "horza"], "Unknown host"),
        ):
            with self.assertRaisesRegex(ValueError, msg):
                controller.main(bad_args)

        installed_versions = {h["name"]: version(1) for h in fleet["hosts"]}
        transport = Mock(spec=controller.Transport)
        transport.installed_version.side_effect = lambda h: installed_versions[h["name"]]
        transport.installed_slots.side_effect = lambda h: h["slots"]
        transport.stage.side_effect = lambda host, *_args: self.root / host["name"] / version(2)
        scheduler = Mock(spec=controller.Scheduler)
        scheduler.workers.return_value = [
            {"platform_properties": {"worker-host": host["name"]}}
            for host in fleet["hosts"]
        ]
        scheduler.worker.return_value = {"is_paused": False, "is_draining": False}

        # Stage 1: deploy only arbitrary while verifying full fleet readiness.
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport),
              patch.object(controller, "inventory", return_value=fleet),
              patch.object(controller, "unpack"),
              patch.object(controller, "verify", side_effect=lambda root: {
                  "version": version(2), "platform": root.name}),
              patch.object(controller, "Scheduler", return_value=scheduler),
              patch.dict(os.environ, {"NATIVELINK_WORKER_AUTO_ROLLOUT": "0"})):
            controller.main([*self.deploy_args(), "--hosts", "arbitrary"])

        self.assertEqual([c.args[0]["name"] for c in transport.stage.call_args_list], ["arbitrary"])
        self.assertEqual(
            [(c.args[0]["name"], c.args[1]) for c in transport.install.call_args_list],
            [("arbitrary", "preflight"), ("arbitrary", "deploy")],
        )
        # fleet_ready checked every static host in the fleet, not just arbitrary.
        checked_hosts = {c.args[0]["name"] for c in scheduler.worker.call_args_list}
        self.assertEqual(checked_hosts, {h["name"] for h in fleet["hosts"]})

        # A retry after a post-commit failure verifies the canary again instead of skipping it.
        installed_versions["arbitrary"] = version(2)
        transport.stage.reset_mock()
        transport.install.reset_mock()
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport),
              patch.object(controller, "inventory", return_value=fleet),
              patch.object(controller, "unpack"),
              patch.object(controller, "verify", side_effect=lambda root: {
                  "version": version(2), "platform": root.name}),
              patch.object(controller, "Scheduler", return_value=scheduler),
              patch.dict(os.environ, {"NATIVELINK_WORKER_AUTO_ROLLOUT": "0"})):
            controller.main([*self.deploy_args(), "--hosts", "arbitrary"])
        self.assertEqual(
            [(c.args[0]["name"], c.args[1]) for c in transport.install.call_args_list],
            [("arbitrary", "preflight"), ("arbitrary", "deploy")],
        )

        # A named host already past the requested release is still a skip.
        installed_versions["arbitrary"] = version(3)
        transport.stage.reset_mock()
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport),
              patch.object(controller, "inventory", return_value=fleet),
              patch.dict(os.environ, {"NATIVELINK_WORKER_AUTO_ROLLOUT": "0"})):
            with self.assertRaises(SystemExit) as skipped:
                controller.main([*self.deploy_args(), "--hosts", "arbitrary"])
        self.assertEqual(skipped.exception.code, policy.SKIPPED)
        transport.stage.assert_not_called()
        installed_versions["arbitrary"] = version(2)

        # If another host in the fleet is already at version(3), --hosts determinist refuses downgrade.
        installed_versions["anaplian"] = version(3)
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport),
              patch.dict(os.environ, {"NATIVELINK_WORKER_AUTO_ROLLOUT": "0"})):
            with self.assertRaisesRegex(RuntimeError, "refusing to downgrade"):
                controller.main([*self.deploy_args(), "--hosts", "determinist"])
        installed_versions["anaplian"] = version(1)

        # Stage 2: full deploy (arbitrary at version(2), remaining 12 hosts at version(1)) proceeds.
        with (patch.object(controller, "controller_state_dir", return_value=self.root),
              patch.object(controller, "Transport", return_value=transport),
              patch.object(controller, "inventory", return_value=fleet),
              patch.object(controller, "unpack"),
              patch.object(controller, "verify", side_effect=lambda root: {
                  "version": version(2), "platform": root.name}),
              patch.object(controller, "Scheduler", return_value=scheduler),
              patch.dict(os.environ, {"NATIVELINK_WORKER_AUTO_ROLLOUT": "0"})):
            controller.main(self.deploy_args())
        self.assertEqual(transport.stage.call_count, len(fleet["hosts"]))
