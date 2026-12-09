"""Exercise real sleeping children, kernel-blocked simulation and agent rejection."""

import importlib.util
import json
import os
import socket
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "nativelink"))
from volume_probe import Probe, sweep
from volume_exporter import Monitor, is_loopback, start
from volume_probe import metric_labels
from volume_agent_hook import check

sys.path.insert(0, str(ROOT / "grafana"))
import alert_preview

spec = importlib.util.spec_from_file_location("installer", ROOT / "nativelink/install-volume-probe.py")
installer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(installer)


class VolumeTests(unittest.TestCase):
    def test_sleeping_filesystem_is_bounded_and_recovers(self):
        probe = Probe("fake volume", timeout=0.1,
                      command=["/bin/sleep", "120"])
        start = time.monotonic()
        sweep([probe])
        self.assertLess(time.monotonic() - start, 1)
        self.assertFalse(probe.up)
        self.assertEqual(probe.last_success, 0)
        child = probe.child
        until = time.monotonic() + 1
        while child.poll() is None and time.monotonic() < until:
            time.sleep(0.01)
        self.assertIsNotNone(child.poll())
        probe.command = ["/usr/bin/true"]
        sweep([probe])
        self.assertTrue(probe.up)
        self.assertGreater(probe.last_success, 0)

    def test_kernel_blocked_child_is_not_waited_on_or_replaced(self):
        child = mock.Mock(pid=12345)
        child.poll.return_value = None
        probe = Probe("blocked", timeout=0.01)
        with mock.patch("volume_probe.subprocess.Popen", return_value=child) as spawn, \
                mock.patch("volume_probe.os.killpg") as kill:
            for _ in range(10):
                sweep([probe])
            self.assertEqual(spawn.call_count, 1)
            self.assertEqual(kill.call_count, 1)
            child.wait.assert_not_called()
            child.communicate.assert_not_called()
        self.assertFalse(probe.up)

    def test_unhealthy_path_does_not_hide_healthy_path(self):
        probes = [Probe("ok", command=["/usr/bin/true"]),
                  Probe("missing", command=["/usr/bin/false"])]
        sweep(probes)
        self.assertTrue(probes[0].up)
        self.assertFalse(probes[1].up)

    def test_missing_executable_fails_closed(self):
        probe = Probe("volume", command=["/nonexistent-probe-command"])
        sweep([probe])
        self.assertFalse(probe.up)
        self.assertFalse(probe.pending)

    def test_never_successful_path_ages_from_monitor_start(self):
        with tempfile.TemporaryDirectory() as temp:
            monitor = Monitor(dict(paths=["/missing"], log_dir=temp))
            monitor.probes[0].created = time.time() - 70
            monitor.rows = [monitor.probes[0].status()]
            metrics = monitor.metrics()
            age = next(line for line in metrics.splitlines()
                       if line.startswith("nativelink_volume_seconds_since_success"))
            self.assertGreater(float(age.rsplit(" ", 1)[1]), 70)
            self.assertLess(float(age.rsplit(" ", 1)[1]), 80)
            self.assertIn("nativelink_volume_last_check_timestamp_seconds", metrics)

    def test_config_reads_host_worker_and_repo_cache_paths(self):
        import plistlib
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            plist = root / "worker.plist"
            plist.write_bytes(plistlib.dumps({"EnvironmentVariables": {
                "NL_WORKER_DATA": "/Volumes/custom/worker"}}))
            rc = root / ".ci.bazelrc"
            rc.write_text('build:ci-linux --disk_cache=/mnt/linux\n'
                          'build:ci-darwin --disk_cache="/Volumes/custom/disk cache"\n'
                          'build:ci-darwin --repository_cache=/Volumes/other/repo\n')
            self.assertEqual(installer.configured_paths(plist, [rc]), [
                "/Volumes/custom", "/Volumes/custom/disk cache", "/Volumes/custom/worker",
                "/Volumes/other", "/Volumes/other/repo"])

    def test_config_includes_startup_output_root_symlinks_and_external_mounts(self):
        import plistlib
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            plist = root / "worker.plist"
            plist.write_bytes(plistlib.dumps({"EnvironmentVariables": {
                "NL_WORKER_DATA": "/Users/brianduff/nativelink/v1.8"}}))
            rc = root / ".ci.bazelrc"
            rc.write_text('build:ci-darwin --disk_cache=/Volumes/ssd/bazel/disk_cache\n'
                          'build:ci-darwin --repository_cache=/Volumes/ssd/bazel/repo_cache\n')
            startup_rc = root / ".ci.darwin.startup.bazelrc"
            output_link = root / "bazel_darwin_ci_output_base"
            output_link.symlink_to("/Volumes/build-storage/ci-output-bases")
            startup_rc.write_text(f"startup --output_user_root={output_link}\n")
            caches_link = root / "Library-Caches"
            caches_link.symlink_to("/Volumes/ssd/bazel/Library-Caches")
            paths = installer.configured_paths(
                plist,
                [rc],
                extra_paths=(str(caches_link),),
                external_mounts=("/Volumes/build-storage", "/Volumes/extra"),
            )
            self.assertEqual(paths, sorted([
                "/Users/brianduff/nativelink/v1.8",
                str(output_link),
                str(caches_link),
                "/Volumes/build-storage",
                "/Volumes/build-storage/ci-output-bases",
                "/Volumes/extra",
                "/Volumes/ssd",
                "/Volumes/ssd/bazel/Library-Caches",
                "/Volumes/ssd/bazel/disk_cache",
                "/Volumes/ssd/bazel/repo_cache",
            ]))

    def test_agent_hook_enforces_non_prompting_tcc_preflight_when_external_volumes_exist(self):
        healthy_response = mock.MagicMock()
        healthy_response.__enter__.return_value.read.return_value = json.dumps({
            "ok": True, "stalled": False, "fresh": True, "unavailable": False,
            "paths": [{"path": "/Volumes/build-storage", "kind": "ok"}],
        }).encode()
        config = dict(
            port=19111,
            paths=["/Volumes/build-storage"],
            external_volumes=["/Volumes/build-storage"],
            agent_labels=["a"],
            agent_binary="fake-agent",
        )
        # Missing both FDA and Removable Volumes fails closed before touching volumes or HTTP check.
        with mock.patch("volume_agent_hook.external_volumes", return_value=["/Volumes/build-storage"]), \
                mock.patch("volume_agent_hook.tcc_preflight", side_effect=[1, 2]), \
                mock.patch("volume_agent_hook.urllib.request.urlopen") as http_call, \
                mock.patch("volume_agent_hook.sweep") as disconnect:
            self.assertEqual(check(config, enforce_tcc=True), 1)
            http_call.assert_not_called()
            self.assertEqual(disconnect.call_count, 2)
            self.assertEqual(disconnect.call_args_list[0].args[0][0].command,
                             ["/bin/launchctl", "disable", f"gui/{os.getuid()}/a"])
            self.assertEqual(disconnect.call_args_list[1].args[0][0].command, ["fake-agent", "stop"])

        # Either FDA=0 or RemovableVolumes=0 permits the normal probe sweep.
        for codes in ([0, 2], [1, 0]):
            with self.subTest(codes=codes), \
                    mock.patch("volume_agent_hook.external_volumes", return_value=["/Volumes/build-storage"]), \
                    mock.patch("volume_agent_hook.tcc_preflight", side_effect=codes), \
                    mock.patch("volume_agent_hook.urllib.request.urlopen", return_value=healthy_response):
                self.assertEqual(check(config, enforce_tcc=True), 0)

        # Hosts with no external volumes skip TCC preflight requirements.
        internal_only = dict(port=19111, paths=["/Volumes/ssd"], external_volumes=[],
                             agent_labels=["a"], agent_binary="fake-agent")
        with mock.patch("volume_agent_hook.external_volumes", return_value=[]), \
                mock.patch("volume_agent_hook.tcc_preflight") as tcc_call, \
                mock.patch("volume_agent_hook.urllib.request.urlopen", return_value=healthy_response):
            self.assertEqual(check(internal_only, enforce_tcc=True), 0)
            tcc_call.assert_not_called()

    def test_scrape_inventory_reuses_only_mac_hosts_and_is_idempotent(self):
        spec = importlib.util.spec_from_file_location(
            "scrape", ROOT / "nativelink/volume-scrape-config.py")
        scrape = importlib.util.module_from_spec(spec)
        # YAML IO is performed by the host's PyYAML; exercise the inventory
        # transform here without adding a runtime dependency to Mac probes.
        with mock.patch.dict(sys.modules, {"yaml": mock.Mock()}):
            spec.loader.exec_module(scrape)
        node = dict(job_name="node", static_configs=[
            dict(targets=["mac.example:9100"], labels=dict(platform="macos", instance="mac")),
            dict(targets=["linux.example:9100"], labels=dict(platform="linux", instance="linux"))])
        original = dict(scrape_configs=[node], global_config="preserved")
        configured = scrape.configure(original)
        self.assertEqual(configured["scrape_configs"][0], node)
        self.assertEqual(configured["global_config"], "preserved")
        self.assertEqual(configured["scrape_configs"][-1]["static_configs"], [
            dict(targets=["mac.example:9111"], labels=dict(instance="mac"))])
        self.assertEqual(scrape.configure(configured), configured)
        with self.assertRaises(ValueError):
            scrape.configure(dict(scrape_configs=[]))

    def test_alerts_and_dashboard_cover_stalls_and_missing_monitor(self):
        alerts = (ROOT / "grafana/alerting/nativelink-volumes.yaml").read_text()
        self.assertIn("nativelink_volume_seconds_since_response", alerts)
        self.assertIn("nativelink_volume_last_check_timestamp_seconds", alerts)
        self.assertIn('up{job="nativelink-volume"}', alerts)
        self.assertIn("nativelink_volume_probe_error", alerts)
        self.assertIn("node_filesystem_avail_bytes", alerts)
        self.assertIn("nl-mac-disk-monitor-missing", alerts)
        self.assertEqual(alerts.count("noDataState: Alerting"), 5)
        self.assertEqual(alerts.count("execErrState: Alerting"), 5)
        dashboard = json.loads((ROOT / "grafana/dashboards/nativelink-workers.json").read_text())
        panel = next(p for p in dashboard["panels"] if p["id"] == 60)
        self.assertEqual(panel["repeat"], "volume_host")
        self.assertIn("nativelink_volume_seconds_since_response", panel["targets"][0]["expr"])
        errors = next(p for p in dashboard["panels"] if p["id"] == 61)
        self.assertIn("nativelink_volume_probe_error", errors["targets"][0]["expr"])

    def test_stall_captures_tcc_on_internal_path(self):
        with tempfile.TemporaryDirectory() as temp:
            monitor = Monitor(dict(paths=["/unavailable"], log_dir=temp))
            with mock.patch("volume_exporter.Probe") as probe:
                monitor.capture_privacy()
                command = probe.call_args.kwargs["command"]
                self.assertIn("com.apple.TCC", command[2])
                self.assertTrue(command[-1].startswith(temp))
                self.assertEqual(probe.call_args.kwargs["timeout"], 10)

    def stalled_response(self, stalled=True, fresh=True, unavailable=False):
        response = mock.MagicMock()
        response.__enter__.return_value.read.return_value = json.dumps({
            "ok": not stalled and not unavailable, "stalled": stalled,
            "fresh": fresh, "unavailable": unavailable,
            "paths": [{"path": "/fake-volume", "kind": "timeout" if stalled else "ok"}],
            "tcc_log": "/internal/tcc.log"}).encode()
        return response

    def test_sustained_stall_fails_fast_and_disconnects(self):
        config = dict(port=19111, paths=["/fake-volume"],
                      agent_labels=["test-agent"], agent_binary="fake-agent")
        with mock.patch("volume_agent_hook.urllib.request.urlopen",
                        return_value=self.stalled_response()), \
                mock.patch("volume_agent_hook.sweep") as run:
            start = time.monotonic()
            self.assertEqual(check(config), 1)
            self.assertLess(time.monotonic() - start, 1)
            disable = run.call_args_list[0].args[0][0]
            self.assertEqual(disable.command[:2], ["/bin/launchctl", "disable"])
            self.assertEqual(run.call_args_list[1].args[0][0].command, ["fake-agent", "stop"])

    def test_transient_stall_fails_job_without_disabling_agents(self):
        config = dict(port=19111, paths=["/fake-volume"],
                      agent_labels=["test-agent"], agent_binary="fake-agent")
        with mock.patch("volume_agent_hook.urllib.request.urlopen", side_effect=[
                self.stalled_response(), self.stalled_response(False)]), \
                mock.patch("volume_agent_hook.sweep") as run:
            self.assertEqual(check(config), 1)
            run.assert_not_called()

    def test_quick_error_does_not_fail_or_disable(self):
        response = mock.MagicMock()
        response.__enter__.return_value.read.return_value = json.dumps({
            "ok": False, "stalled": False, "fresh": True, "unavailable": False,
            "paths": ["/cache"]}).encode()
        with mock.patch("volume_agent_hook.urllib.request.urlopen", return_value=response), \
                mock.patch("volume_agent_hook.sweep") as run:
            self.assertEqual(check(dict(port=19111, paths=["/cache"],
                                       agent_labels=["a"], agent_binary="x")), 0)
            run.assert_not_called()

    def test_unavailable_monitor_fails_job_without_disabling_agents(self):
        with mock.patch("volume_agent_hook.urllib.request.urlopen", side_effect=OSError("down")), \
                mock.patch("volume_agent_hook.sweep") as run:
            self.assertEqual(check(dict(port=19111, paths=["/volume"],
                                       agent_labels=["a"], agent_binary="fake-agent")), 1)
            run.assert_not_called()

    def test_probe_kinds_distinguish_error_from_timeout(self):
        failing = Probe("missing", command=["/usr/bin/false"])
        hanging = Probe("blocked", timeout=0.1, command=["/bin/sleep", "120"])
        sweep([failing, hanging])
        self.assertEqual((failing.kind, hanging.kind), ("error", "timeout"))
        self.assertGreater(failing.last_response, 0)
        self.assertEqual(hanging.last_response, 0)

    def test_quick_failure_is_not_a_stall(self):
        with tempfile.TemporaryDirectory() as temp:
            monitor = Monitor(dict(paths=["/missing"], log_dir=temp))
            monitor.probes[0].command = ["/usr/bin/false"]
            sweep(monitor.probes)
            monitor.rows = [p.status() for p in monitor.probes]
            monitor.generation = 1
            monitor.condition.wait_for = lambda *_a, **_k: True
            result = monitor.check()
            self.assertFalse(result["ok"])
            self.assertFalse(result["stalled"])
            self.assertIn('nativelink_volume_probe_error{host=', monitor.metrics())

    def test_launch_failure_is_unavailable_and_fails_job_without_disabling(self):
        with tempfile.TemporaryDirectory() as temp:
            monitor = Monitor(dict(paths=["/volume"], log_dir=temp))
            with mock.patch("volume_probe.subprocess.Popen", side_effect=OSError("EMFILE")):
                sweep(monitor.probes)
            self.assertEqual(monitor.probes[0].kind, "unavailable")
            monitor.rows = [p.status() for p in monitor.probes]
            monitor.generation = 1
            monitor.condition.wait_for = lambda *_a, **_k: True
            result = monitor.check()
            self.assertFalse(result["stalled"])
            self.assertTrue(result["unavailable"])
            response = mock.MagicMock()
            response.__enter__.return_value.read.return_value = json.dumps(result).encode()
            with mock.patch("volume_agent_hook.urllib.request.urlopen", return_value=response), \
                    mock.patch("volume_agent_hook.sweep") as run:
                self.assertEqual(check(dict(port=19111, paths=["/volume"],
                                           agent_labels=["a"], agent_binary="x")), 1)
                run.assert_not_called()

    def test_monitor_that_never_ran_fails_job_without_disabling_agents(self):
        with tempfile.TemporaryDirectory() as temp:
            monitor = Monitor(dict(paths=["/volume"], log_dir=temp))
            monitor.condition.wait_for = lambda *_a, **_k: False  # no fresh sweep
            result = monitor.check()
            self.assertFalse(result["stalled"])
            self.assertTrue(result["unavailable"])
            self.assertFalse(result["fresh"])
            response = mock.MagicMock()
            response.__enter__.return_value.read.return_value = json.dumps(result).encode()
            with mock.patch("volume_agent_hook.urllib.request.urlopen", return_value=response), \
                    mock.patch("volume_agent_hook.sweep") as run:
                self.assertEqual(check(dict(port=19111, paths=["/volume"],
                                           agent_labels=["a"], agent_binary="x")), 1)
                run.assert_not_called()

    def test_unconfirmed_stall_logs_distinct_message_and_keeps_agents(self):
        with mock.patch("volume_agent_hook.urllib.request.urlopen", side_effect=[
                self.stalled_response(), OSError("second check refused")]), \
                mock.patch("volume_agent_hook.sweep") as run, \
                mock.patch("sys.stderr") as err:
            self.assertEqual(check(dict(port=19111, paths=["/fake-volume"],
                                       agent_labels=["a"], agent_binary="x")), 1)
            run.assert_not_called()
            written = "".join(c.args[0] for c in err.write.call_args_list if c.args)
            self.assertIn("VOLUME STALL UNCONFIRMED", written)
            self.assertNotIn("recovered", written)

    def test_stale_timeout_rows_do_not_count_as_stall(self):
        with tempfile.TemporaryDirectory() as temp:
            monitor = Monitor(dict(paths=["/volume"], log_dir=temp))
            hanging = Probe("blocked", timeout=0.1, command=["/bin/sleep", "120"])
            sweep([hanging])
            monitor.rows = [hanging.status()]
            monitor.generation = 1
            monitor.condition.wait_for = lambda *_a, **_k: False
            result = monitor.check()
            self.assertFalse(result["fresh"])
            self.assertTrue(result["unavailable"])
            self.assertFalse(result["stalled"])
            self.assertEqual(result["paths"][0]["kind"], "timeout")

    def test_stale_timeout_snapshot_fails_job_without_disabling_agents(self):
        stale = self.stalled_response(stalled=True, fresh=False, unavailable=True)
        with mock.patch("volume_agent_hook.urllib.request.urlopen",
                        side_effect=[stale, stale]), \
                mock.patch("volume_agent_hook.sweep") as run, \
                mock.patch("sys.stderr") as err:
            self.assertEqual(check(dict(port=19111, paths=["/fake-volume"],
                                       agent_labels=["a"], agent_binary="x")), 1)
            run.assert_not_called()
            written = "".join(c.args[0] for c in err.write.call_args_list if c.args)
            self.assertIn("VOLUME PROBE UNAVAILABLE", written)
            self.assertNotIn("recovered", written)
            self.assertNotIn("VOLUME STALL:", written)

    def test_stale_confirmation_is_unconfirmed_and_keeps_agents(self):
        with mock.patch("volume_agent_hook.urllib.request.urlopen", side_effect=[
                self.stalled_response(),
                self.stalled_response(stalled=True, fresh=False, unavailable=True)]), \
                mock.patch("volume_agent_hook.sweep") as run, \
                mock.patch("sys.stderr") as err:
            self.assertEqual(check(dict(port=19111, paths=["/fake-volume"],
                                       agent_labels=["a"], agent_binary="x")), 1)
            run.assert_not_called()
            written = "".join(c.args[0] for c in err.write.call_args_list if c.args)
            self.assertIn("VOLUME STALL UNCONFIRMED", written)
            self.assertNotIn("recovered", written)

    def test_unavailable_confirmation_is_unconfirmed_and_keeps_agents(self):
        with mock.patch("volume_agent_hook.urllib.request.urlopen", side_effect=[
                self.stalled_response(),
                self.stalled_response(stalled=False, fresh=False, unavailable=True)]), \
                mock.patch("volume_agent_hook.sweep") as run, \
                mock.patch("sys.stderr") as err:
            self.assertEqual(check(dict(port=19111, paths=["/fake-volume"],
                                       agent_labels=["a"], agent_binary="x")), 1)
            run.assert_not_called()
            written = "".join(c.args[0] for c in err.write.call_args_list if c.args)
            self.assertIn("VOLUME STALL UNCONFIRMED", written)
            self.assertNotIn("recovered", written)

    def test_alert_preview_evaluate_reads_condition_and_checks_outputs(self):
        rule = dict(condition="C", data=[dict(model=dict(expr="original"))])

        def reply(frames, status=200):
            body = dict(results=dict(C=dict(status=status, frames=frames)))
            response = mock.MagicMock()
            response.read.return_value = json.dumps(body).encode()
            response.__enter__.return_value = response
            return response

        frames = [dict(data=dict(values=[[1], [1]]))]
        with mock.patch("alert_preview.urllib.request.urlopen",
                        return_value=reply(frames)) as opened:
            alert_preview.evaluate("http://grafana", rule, "vector(5)", 1)
        request = opened.call_args.args[0]
        self.assertEqual(request.full_url, "http://grafana/api/v1/eval")
        sent = json.loads(request.data)
        self.assertEqual(sent["condition"], "C")
        self.assertEqual(sent["data"][0]["model"]["expr"], "vector(5)")
        self.assertEqual(rule["data"][0]["model"]["expr"], "original")
        with mock.patch("alert_preview.urllib.request.urlopen", return_value=reply(frames)):
            with self.assertRaises(AssertionError):
                alert_preview.evaluate("http://grafana", rule, "vector(5)", 0)

    def test_label_values_use_exposition_escapes(self):
        self.assertEqual(metric_labels(path='/Vol/ü"x\\y\tz\n'),
                         'path="/Vol/ü\\"x\\\\y\tz\\n"')

    def fixture(self, temp, **overrides):
        with socket.socket() as probe_socket:
            probe_socket.bind(("127.0.0.1", 0))
            port = probe_socket.getsockname()[1]
        config = dict(port=port, paths=[], log_dir=temp, agent_labels=[],
                      listen_address="127.0.0.1", agent_binary="/usr/bin/true")
        config.update(overrides)
        return config

    def post(self, config, path="/check"):
        request = urllib.request.Request(
            f"http://127.0.0.1:{config['port']}{path}", data=b"", method="POST")
        return urllib.request.urlopen(request, timeout=10)

    def test_exporter_check_handshake_against_hanging_probe(self):
        with tempfile.TemporaryDirectory() as temp:
            config = self.fixture(temp)
            monitor, loopback = start(config, "/simulated-stalled-volume")
            threading_serve = __import__("threading").Thread(
                target=loopback.serve_forever, daemon=True)
            threading_serve.start()
            try:
                began = time.monotonic()
                with self.post(config) as response:
                    result = json.load(response)
                self.assertLess(time.monotonic() - began, 7)
                self.assertFalse(result["ok"])
                self.assertTrue(result["stalled"])
                self.assertTrue(result["tcc_log"].startswith(temp))
                with self.assertRaises(urllib.error.HTTPError) as other:
                    self.post(config, "/other")
                self.assertEqual(other.exception.code, 403)
                with self.assertRaises(urllib.error.HTTPError) as get:
                    urllib.request.urlopen(
                        f"http://127.0.0.1:{config['port']}/check", timeout=5)
                self.assertEqual(get.exception.code, 404)
                # The real hook, with a stub agent and no labels, rejects the job.
                self.assertEqual(check(dict(config, paths=["/simulated-stalled-volume"])), 1)
            finally:
                loopback.shutdown()

    def test_check_is_loopback_only_and_injection_guarded(self):
        self.assertTrue(is_loopback("127.0.0.1"))
        self.assertFalse(is_loopback("100.64.0.9"))
        with tempfile.TemporaryDirectory() as temp:
            with self.assertRaises(ValueError):
                start(self.fixture(temp, agent_labels=["real"]), "/x")
            with self.assertRaises(ValueError):
                start(self.fixture(temp, port=9111), "/x")

    def test_sweep_survives_killpg_permission_error(self):
        probe = Probe("fake volume", timeout=0.1, command=["/bin/sleep", "120"])
        with mock.patch("volume_probe.os.killpg", side_effect=PermissionError):
            sweep([probe])
        # The probe runs in its own session, so nothing else reaps it.
        self.addCleanup(lambda: (probe.child.kill(), probe.child.wait()))
        self.assertEqual(probe.kind, "timeout")
        self.assertFalse(probe.up)

    def test_crashed_loop_exits_even_when_logging_fails(self):
        with tempfile.TemporaryDirectory() as temp:
            monitor = Monitor(dict(paths=["/volume"], log_dir=temp))
            with mock.patch.object(monitor, "loop", side_effect=RuntimeError("boom")), \
                    mock.patch("builtins.print", side_effect=OSError("disk full")), \
                    mock.patch("volume_exporter.os._exit") as exit_process:
                try:
                    monitor.run()
                except OSError:
                    pass
            exit_process.assert_called_once_with(1)

    def test_loopback_check_survives_failed_tailscale_bind(self):
        with tempfile.TemporaryDirectory() as temp:
            config = self.fixture(temp, listen_address="203.0.113.1", paths=["/"])
            monitor, loopback = start(config)
            __import__("threading").Thread(target=loopback.serve_forever, daemon=True).start()
            try:
                with self.post(config) as response:
                    self.assertIn("stalled", json.load(response))
            finally:
                loopback.shutdown()


if __name__ == "__main__":
    unittest.main()
