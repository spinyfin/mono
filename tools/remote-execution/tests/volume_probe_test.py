"""Exercise real sleeping children, kernel-blocked simulation and agent rejection."""

import importlib.util
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "nativelink"))
from volume_probe import Probe, sweep
from volume_exporter import Monitor
from volume_agent_hook import check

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
        self.assertIn("nativelink_volume_seconds_since_success", alerts)
        self.assertIn("nativelink_volume_last_check_timestamp_seconds", alerts)
        self.assertIn('up{job="nativelink-volume"}', alerts)
        self.assertEqual(alerts.count("noDataState: Alerting"), 2)
        self.assertEqual(alerts.count("execErrState: Alerting"), 2)
        dashboard = json.loads((ROOT / "grafana/dashboards/nativelink-workers.json").read_text())
        panel = next(p for p in dashboard["panels"] if p["id"] == 60)
        self.assertEqual(panel["repeat"], "volume_host")
        self.assertIn("nativelink_volume_seconds_since_success", panel["targets"][0]["expr"])

    def test_stall_captures_tcc_on_internal_path(self):
        with tempfile.TemporaryDirectory() as temp:
            monitor = Monitor(dict(paths=["/unavailable"], log_dir=temp))
            with mock.patch("volume_exporter.Probe") as probe:
                monitor.capture_privacy()
                command = probe.call_args.kwargs["command"]
                self.assertIn("com.apple.TCC", command[2])
                self.assertTrue(command[-1].startswith(temp))
                self.assertEqual(probe.call_args.kwargs["timeout"], 10)

    def test_test_job_fails_fast_and_disconnects(self):
        config = dict(port=19111, paths=["/fake-volume"],
                      agent_labels=["test-agent"], agent_binary="fake-agent")
        response = mock.MagicMock()
        response.__enter__.return_value.read.return_value = json.dumps({
            "ok": False, "paths": ["/fake-volume"], "tcc_log": "/internal/tcc.log"}).encode()
        with mock.patch("volume_agent_hook.urllib.request.urlopen", return_value=response), \
                mock.patch("volume_agent_hook.sweep") as run:
            start = time.monotonic()
            self.assertEqual(check(config), 1)
            self.assertLess(time.monotonic() - start, 1)
            disable = run.call_args_list[0].args[0][0]
            self.assertEqual(disable.command[:2], ["/bin/launchctl", "disable"])
            self.assertEqual(run.call_args_list[1].args[0][0].command, ["fake-agent", "stop"])

    def test_unavailable_monitor_fails_closed(self):
        with mock.patch("volume_agent_hook.urllib.request.urlopen", side_effect=OSError("down")), \
                mock.patch("volume_agent_hook.sweep") as run:
            self.assertEqual(check(dict(port=19111, paths=["/volume"],
                                       agent_labels=[], agent_binary="fake-agent")), 1)
            self.assertEqual(run.call_args_list[-1].args[0][0].command, ["fake-agent", "stop"])


if __name__ == "__main__":
    unittest.main()
