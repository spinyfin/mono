"""Tests for Prometheus config validation, publishing, and node_exporter setup."""

import json
import os
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

HERE = Path(__file__).resolve().parent
NODE_EXPORTER_DIR = HERE.parent / "node_exporter"
sys.path.append(str(HERE.parent))

import install
from validate import run_promtool, validate_config

# Live jobs on headcrash referenced by grafana/dashboards/buildkite-pipelines.json
# whose targets and intervals are not yet checked into the repo. Diff against the
# live /etc/prometheus/prometheus.yml on headcrash, add them to prometheus.yml and
# REQUIRED_JOBS in validate.py, and remove them here before enabling the helper.
UNVERSIONED_LIVE_JOBS = frozenset({"buildkite", "buildkite-agents"})


def _extract_job_names(text):
    """Collect job names from PromQL job="a" and job=~"a|b" label matchers."""
    found = set()
    for op, value in re.findall(r'job(=~?)"([^"]+)"', text):
        if op == "=":
            found.add(value)
        else:
            for part in value.split("|"):
                if part:
                    found.add(part)
    return found


def _iter_strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for child in value.values():
            yield from _iter_strings(child)
    elif isinstance(value, list):
        for item in value:
            yield from _iter_strings(item)


class PrometheusConfigTest(unittest.TestCase):
    def setUp(self):
        self.valid_text = (HERE / "prometheus.yml").read_text()

    def test_versioned_config_is_valid(self):
        config = validate_config(self.valid_text)
        jobs = {job["job_name"]: job for job in config["scrape_configs"]}
        self.assertEqual(
            {"prometheus", "nativelink", "nativelink-pool", "node", "nativelink-volume", "fseventsd"},
            set(jobs),
        )
        self.assertEqual("15s", jobs["nativelink-volume"]["scrape_interval"])
        self.assertEqual("5s", jobs["nativelink-volume"]["scrape_timeout"])
        self.assertEqual("30s", jobs["fseventsd"]["scrape_interval"])
        self.assertEqual("10s", jobs["fseventsd"]["scrape_timeout"])
        macos = [
            sc["labels"]["instance"]
            for sc in jobs["node"]["static_configs"]
            if sc["labels"]["platform"] == "macos"
        ]
        self.assertEqual(
            macos,
            [sc["labels"]["instance"] for sc in jobs["nativelink-volume"]["static_configs"]],
        )
        self.assertEqual(
            macos,
            [sc["labels"]["instance"] for sc in jobs["fseventsd"]["static_configs"]],
        )
        instances = [sc["labels"]["instance"] for sc in jobs["node"]["static_configs"]]
        self.assertEqual(
            ["headcrash", "empiricist", "diziet", "zoologist", "anaplian", "arbitrary", "determinist", "rascal", "skaffen", "zakalwe"],
            instances,
        )
        run_promtool(HERE / "prometheus.yml", syntax_only=True)

    def test_promtool_rejects_invalid_config(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.yml"
            bad.write_text("global:\n  scrape_interval: nonsense\n")
            with self.assertRaises(subprocess.CalledProcessError):
                run_promtool(bad, syntax_only=True)

    def test_rejects_wildcard_and_non_loopback_hub_targets(self):
        bad_configs = [
            self.valid_text.replace("100.96.159.44:9100", "0.0.0.0:9100"),
            self.valid_text.replace("127.0.0.1:8889", "100.96.159.44:8889"),
            self.valid_text.replace("worker_id: anaplian, ", ""),
            self.valid_text.replace("pool: macos", "pool: linux", 1),
            self.valid_text.replace("job_name: nativelink-pool", "job_name: nativelink"),
            self.valid_text.replace("instance: zakalwe", "instance: anaplian"),
            self.valid_text.replace("100.97.39.14:9100", "192.168.1.50:9100"),
            self.valid_text.replace("job_name: nativelink-volume", "job_name: nativelink-volumes"),
            self.valid_text.replace("100.97.39.14:9111", "100.97.39.14:9113"),
            self.valid_text.replace("100.97.39.14:9112", "192.168.1.50:9112"),
            "global:\n\tscrape_interval: 15s\n",
            "global:\n  scrape_interval: 15s\n  scrape_interval: 30s\n",
        ]
        for bad in bad_configs:
            with self.subTest(bad=bad[:60]):
                with self.assertRaises(ValueError):
                    validate_config(bad)

    def test_publish_validates_with_promtool_before_writing(self):
        with tempfile.TemporaryDirectory() as tmp:
            config_path = Path(tmp) / "prometheus.yml"
            config_path.write_text("original\n")
            check_config = Mock(side_effect=subprocess.CalledProcessError(1, "promtool"))
            reload_service = Mock()

            with patch.object(os, "fchown", lambda *_: None):
                with self.assertRaises(subprocess.CalledProcessError):
                    install.publish(self.valid_text, config_path, check_config, reload_service)

            self.assertEqual("original\n", config_path.read_text())
            reload_service.assert_not_called()

    def test_publish_reloads_on_change_and_skips_when_unchanged(self):
        with tempfile.TemporaryDirectory() as tmp:
            config_path = Path(tmp) / "prometheus.yml"
            check_config = Mock()
            reload_service = Mock()
            owner = (os.getuid(), os.getgid())

            reloaded = install.publish(self.valid_text, config_path, check_config, reload_service, owner=owner)
            self.assertTrue(reloaded)
            self.assertEqual(self.valid_text, config_path.read_text())
            reload_service.assert_called_once_with()
            self.assertFalse((Path(tmp) / ".reload-required").exists())

            mtime_before = config_path.stat().st_mtime_ns
            reloaded_again = install.publish(self.valid_text, config_path, check_config, reload_service, owner=owner)
            self.assertFalse(reloaded_again)
            self.assertEqual(mtime_before, config_path.stat().st_mtime_ns)
            reload_service.assert_called_once_with()

    def test_extract_job_names(self):
        self.assertEqual(
            {"node", "buildkite", "buildkite-agents"},
            _extract_job_names('up{job="node"} + sum(up{job=~"buildkite|buildkite-agents"})'),
        )

    def test_alerting_jobs_exist_in_prometheus_config(self):
        config = validate_config(self.valid_text)
        jobs = {job["job_name"] for job in config["scrape_configs"]}
        alerting_dir = HERE.parent / "grafana" / "alerting"
        referenced = set()
        for path in sorted(alerting_dir.glob("*.yaml")):
            referenced.update(_extract_job_names(path.read_text()))
        self.assertTrue(referenced, "grafana/alerting must name at least one Prometheus job")
        self.assertTrue(
            referenced <= jobs,
            f"alert rules reference scrape jobs missing from prometheus.yml: {sorted(referenced - jobs)}",
        )

    def test_dashboard_jobs_exist_in_prometheus_config(self):
        config = validate_config(self.valid_text)
        jobs = {job["job_name"] for job in config["scrape_configs"]}
        dashboards_dir = HERE.parent / "grafana" / "dashboards"
        referenced = set()
        for path in sorted(dashboards_dir.glob("*.json")):
            data = json.loads(path.read_text())
            for text in _iter_strings(data):
                referenced.update(_extract_job_names(text))
        self.assertTrue(referenced, "grafana/dashboards must name at least one Prometheus job")
        self.assertTrue(
            UNVERSIONED_LIVE_JOBS.isdisjoint(jobs),
            f"remove now-versioned jobs from UNVERSIONED_LIVE_JOBS: {sorted(UNVERSIONED_LIVE_JOBS & jobs)}",
        )
        missing = referenced - jobs - UNVERSIONED_LIVE_JOBS
        self.assertFalse(
            missing,
            f"dashboards reference scrape jobs missing from prometheus.yml: {sorted(missing)}",
        )

    def test_publish_retries_reload_after_failed_reload(self):
        with tempfile.TemporaryDirectory() as tmp:
            config_path = Path(tmp) / "prometheus.yml"
            check_config = Mock()
            reload_service = Mock(side_effect=[subprocess.CalledProcessError(1, "systemctl"), None])
            owner = (os.getuid(), os.getgid())

            with self.assertRaises(subprocess.CalledProcessError):
                install.publish(self.valid_text, config_path, check_config, reload_service, owner=owner)
            self.assertTrue((Path(tmp) / ".reload-required").exists())

            reloaded = install.publish(self.valid_text, config_path, check_config, reload_service, owner=owner)
            self.assertTrue(reloaded)
            self.assertEqual(2, reload_service.call_count)
            self.assertFalse((Path(tmp) / ".reload-required").exists())

    def test_ensure_can_reload_requires_yes(self):
        install.ensure_can_reload(run=lambda *_, **__: subprocess.CompletedProcess([], 0, stdout="yes\n"))
        with self.assertRaisesRegex(RuntimeError, "CanReload"):
            install.ensure_can_reload(run=lambda *_, **__: subprocess.CompletedProcess([], 0, stdout="no\n"))

    def test_reload_and_verify_checks_metrics(self):
        run_reload = Mock()
        samples = iter([(1.0, 100.0), (1.0, 100.0), (1.0, 105.0)])
        install.reload_and_verify(
            run_reload,
            fetch_metrics=lambda: next(samples),
            timeout_seconds=5.0,
            poll_interval=0.1,
            sleep=lambda _: None,
            monotonic=iter([0.0, 0.1, 0.2]).__next__,
        )
        run_reload.assert_called_once_with()

        with self.assertRaisesRegex(RuntimeError, "did not succeed"):
            install.reload_and_verify(
                Mock(),
                fetch_metrics=lambda: (0.0, 100.0),
                timeout_seconds=1.0,
                poll_interval=0.1,
                sleep=lambda _: None,
                monotonic=iter([0.0, 1.5]).__next__,
            )


class NodeExporterSetupTest(unittest.TestCase):
    def test_macos_plist_has_keepalive_and_throttle(self):
        plist_bytes = (NODE_EXPORTER_DIR / "com.brianduff.node_exporter.plist").read_bytes()
        plist = plistlib.loads(plist_bytes)
        self.assertEqual("com.brianduff.node_exporter", plist["Label"])
        self.assertIs(True, plist["RunAtLoad"])
        self.assertIs(True, plist["KeepAlive"])
        self.assertGreater(plist["ThrottleInterval"], 0)
        self.assertIn("USER_HOME", plist["ProgramArguments"][1])

    def test_scripts_never_bind_wildcard(self):
        for name in ("run-macos.sh", "setup-macos.sh", "setup-ubuntu.sh"):
            lines = [
                line for line in (NODE_EXPORTER_DIR / name).read_text().splitlines()
                if not line.lstrip().startswith("#")
            ]
            self.assertNotIn("0.0.0.0", "\n".join(lines), msg=f"{name} must not bind to 0.0.0.0")

    def test_macos_setup_migrates_homebrew_service(self):
        setup = (NODE_EXPORTER_DIR / "setup-macos.sh").read_text()
        self.assertIn("sh.brew.node_exporter", setup)
        self.assertIn("com.brianduff.node_exporter", setup)
        runner = (NODE_EXPORTER_DIR / "run-macos.sh").read_text()
        self.assertIn("tailscale", runner)
        self.assertIn(":9100", runner)

    def test_ubuntu_setup_supports_hub_and_worker_modes(self):
        setup = (NODE_EXPORTER_DIR / "setup-ubuntu.sh").read_text()
        self.assertIn("127.0.0.1:9100", setup)
        self.assertIn("prometheus-node-exporter", setup)
        self.assertIn("tailscale", setup)
        self.assertIn("tailscaled.service", setup)
        self.assertIn("StartLimitIntervalSec=0", setup)
        self.assertIn("Restart=always", setup)
        self.assertIn("daemon-reload", setup)
        self.assertIn("sport = :9100", setup)
        self.assertIn("systemctl --user disable --now node-exporter.service", setup)
        self.assertIn("prometheus-node-exporter.service", setup)


if __name__ == "__main__":
    unittest.main()
