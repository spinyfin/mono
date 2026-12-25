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
from validate import REQUIRED_JOBS, load_inventory, run_promtool, validate_config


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
        expected_jobs = set(REQUIRED_JOBS)
        if load_inventory().get("ephemeral_hosts"):
            expected_jobs.add("node-ephemeral")
        self.assertEqual(expected_jobs, set(jobs))
        self.assertEqual(["127.0.0.1:9109"], jobs["buildkite"]["static_configs"][0]["targets"])
        self.assertEqual(
            ["127.0.0.1:9110"],
            jobs["buildkite-agents"]["static_configs"][0]["targets"],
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
        self.assertEqual({host["name"] for host in load_inventory()["hosts"]}, set(instances))
        run_promtool(HERE / "prometheus.yml", syntax_only=True)

    def test_rejects_inventory_drift_even_when_all_mac_jobs_agree(self):
        for name in ("gravitas", "killingtime", "headcrash", "empiricist"):
            with self.subTest(name=name):
                missing = re.sub(
                    rf'      - targets: \[.*\]\n        labels: \{{ instance: {name}[^}}]*\}}\n',
                    "",
                    self.valid_text,
                )
                self.assertNotEqual(missing, self.valid_text)
                with self.assertRaisesRegex(ValueError, f"missing=.*{name}"):
                    validate_config(missing)
                renamed = self.valid_text.replace(name, "unknown-worker")
                with self.assertRaisesRegex(ValueError, "unexpected=.*unknown-worker"):
                    validate_config(renamed)

    def test_new_release_hosts_require_scrape_targets(self):
        for platform in ("darwin-arm64", "linux-x86_64"):
            with self.subTest(platform=platform):
                inventory = load_inventory()
                inventory["hosts"].append({"name": "new-worker", "platform": platform})
                with self.assertRaisesRegex(ValueError, "missing=.*new-worker"):
                    validate_config(self.valid_text, inventory)

    def _config_without_ephemeral_job(self):
        return re.sub(
            r"  - job_name: node-ephemeral\n.*?(?=  # Mac volume probe)",
            "",
            self.valid_text,
            flags=re.DOTALL,
        )

    def _ephemeral_fixture(self, name="spot-a"):
        entry = (
            f'      - targets: ["{name}:9100"]\n'
            "        labels:\n"
            "          job: node\n"
            f"          instance: {name}\n"
            "          platform: linux\n"
            f"          worker_id: {name}\n"
            "          pool: linux\n"
            "          tier: spot\n"
        )
        job = "  - job_name: node-ephemeral\n    static_configs:\n" + entry + "\n"
        text = self._config_without_ephemeral_job().replace(
            "  # Mac volume probe",
            job + "  # Mac volume probe",
        )
        inventory = load_inventory()
        inventory["ephemeral_hosts"] = [
            {"name": name, "platform": "linux-x86_64", "tier": "spot", "slots": 16}
        ]
        return text, inventory, entry

    def test_empty_or_omitted_ephemeral_hosts_validates_without_job(self):
        text = self._config_without_ephemeral_job()
        self.assertNotIn("node-ephemeral", text)

        empty_inventory = load_inventory()
        empty_inventory["ephemeral_hosts"] = []
        validate_config(text, empty_inventory)

        omitted_inventory = load_inventory()
        omitted_inventory.pop("ephemeral_hosts", None)
        validate_config(text, omitted_inventory)

        with self.assertRaisesRegex(ValueError, "node-ephemeral:.*missing=.*spot-a"):
            _, inventory_with_host, _ = self._ephemeral_fixture()
            validate_config(text, inventory_with_host)

    def test_new_ephemeral_host_requires_scrape_target(self):
        base_text, inventory, _ = self._ephemeral_fixture("spot-a")
        inventory["ephemeral_hosts"].append(
            {"name": "second-spot", "platform": "linux-x86_64", "tier": "spot", "slots": 16}
        )
        with self.assertRaisesRegex(ValueError, "node-ephemeral:.*missing=.*second-spot"):
            validate_config(base_text, inventory)

        entry = ('      - targets: ["second-spot:9100"]\n'
                 '        labels: { job: node, instance: second-spot, platform: linux, '
                 'worker_id: second-spot, pool: linux, tier: spot }\n')
        text = base_text.replace('  # Mac volume probe', entry + '\n  # Mac volume probe')
        validate_config(text, inventory)

    def test_ephemeral_target_requires_inventory_entry(self):
        text, inventory, _ = self._ephemeral_fixture("spot-a")
        inventory["ephemeral_hosts"] = []
        with self.assertRaisesRegex(ValueError, "node-ephemeral:.*unexpected=.*spot-a"):
            validate_config(text, inventory)

        inventory.pop("ephemeral_hosts")
        with self.assertRaisesRegex(ValueError, "node-ephemeral:.*unexpected=.*spot-a"):
            validate_config(text, inventory)

    def test_ephemeral_target_and_labels_must_match_inventory(self):
        text, inventory, entry = self._ephemeral_fixture("spot-a")
        mutations = [
            (entry.replace("spot-a:9100", "other:9100"), "expected target"),
            (entry.replace("9100", "9101"), "expected target"),
            (entry.replace('["spot-a:9100"]', '["spot-a:9100", "other:9100"]'), "expected target"),
            (entry + entry, "duplicate instance"),
            (entry.replace("          instance: spot-a\n", ""), "entry missing instance label"),
            (entry.replace("instance: spot-a", "instance: other"), "missing=.*spot-a.*unexpected=.*other"),
        ]
        for label in ("job: node", "platform: linux", "worker_id: spot-a", "pool: linux", "tier: spot"):
            mutations.append((entry.replace(label, label.split(":")[0] + ": wrong"), "labels must match"))
            mutations.append((entry.replace("          " + label + "\n", ""), "labels must match"))
        for replacement, message in mutations:
            with self.subTest(replacement=replacement):
                with self.assertRaisesRegex(ValueError, message):
                    validate_config(text.replace(entry, replacement), inventory)

    def test_each_mac_exporter_requires_every_host_and_matching_address(self):
        for port in (9111, 9112):
            with self.subTest(port=port):
                missing = self.valid_text.replace(
                    f'      - targets: ["100.121.253.24:{port}"]\n'
                    '        labels: { instance: gravitas }\n', ""
                )
                with self.assertRaisesRegex(ValueError, "Mac targets must match"):
                    validate_config(missing)
                with self.assertRaisesRegex(ValueError, "Mac targets must match"):
                    validate_config(self.valid_text.replace(f"100.121.253.24:{port}", f"100.121.253.25:{port}"))

    def test_installed_inventory_is_required(self):
        inventory = load_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            with patch("validate.__file__", str(Path(tmp) / "validate.py")):
                with self.assertRaises(FileNotFoundError):
                    validate_config(self.valid_text)
                (Path(tmp) / "hosts.json").write_text(json.dumps(inventory))
                self.assertEqual(inventory, load_inventory())
                validate_config(self.valid_text)

    def test_connected_workers_threshold_uses_reported_expected_count(self):
        dashboard = json.loads((HERE.parent / "grafana/dashboards/nativelink-overview.json").read_text())
        panel = next(panel for panel in dashboard["panels"] if panel["id"] == 142)
        self.assertEqual(
            "nativelink_hub_connected_workers / nativelink_hub_expected_workers",
            panel["targets"][0]["expr"],
        )
        defaults = panel["fieldConfig"]["defaults"]
        self.assertEqual("percentunit", defaults["unit"])
        self.assertEqual({"color": "green", "value": 1}, defaults["thresholds"]["steps"][-1])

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
            self.valid_text.replace("127.0.0.1:9109", "100.96.159.44:9109"),
            self.valid_text.replace("job_name: buildkite-agents", "job_name: buildkite"),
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
        missing = referenced - jobs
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

    def run_ubuntu_setup(self, mode, root):
        """Run setup-ubuntu.sh against fake host commands, rooted in a scratch directory."""
        bin_dir = root / "bin"
        bin_dir.mkdir(exist_ok=True)
        for name, body in {
            "tailscale": "echo 100.64.0.7",
            "dpkg": "exit 0",
            "systemctl": "exit 0",
            "sudo": 'exec "$@"',
        }.items():
            (bin_dir / name).write_text(f"#!/bin/sh\n{body}\n")
            (bin_dir / name).chmod(0o755)
        (root / "etc/default").mkdir(parents=True, exist_ok=True)
        subprocess.run(
            ["bash", str(NODE_EXPORTER_DIR / "setup-ubuntu.sh"), "--mode", mode],
            env={
                **os.environ,
                "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
                "NODE_EXPORTER_SETUP_ROOT": str(root),
            },
            check=True,
            capture_output=True,
        )
        return (root / "etc/default/prometheus-node-exporter").read_text()

    def test_ubuntu_worker_reports_filesystems_under_mnt(self):
        with tempfile.TemporaryDirectory() as tmp:
            first = self.run_ubuntu_setup("worker", Path(tmp))
            second = self.run_ubuntu_setup("worker", Path(tmp))
        self.assertEqual(
            first,
            'ARGS="--web.listen-address=100.64.0.7:9100 '
            "--collector.filesystem.mount-points-exclude="
            '^/(dev|proc|run|sys|media|var/lib/docker/.+|var/lib/containers/storage/.+)($|/)"\n',
        )
        self.assertEqual(second, first)

    def test_ubuntu_hub_keeps_the_packaged_mount_exclusions(self):
        with tempfile.TemporaryDirectory() as tmp:
            rendered = self.run_ubuntu_setup("hub", Path(tmp))
        self.assertEqual(rendered, 'ARGS="--web.listen-address=127.0.0.1:9100"\n')


if __name__ == "__main__":
    unittest.main()
