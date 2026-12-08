"""Offline smoke and installation contract tests; never contact the live host."""

import configparser
import contextlib
import copy
import io
import json
import os
from pathlib import Path
import runpy
import shlex
import sys
import tempfile
import unittest
from unittest.mock import patch

import install

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "grafana"))
from validate import normalize_dashboard


class SourcesTest(unittest.TestCase):
    def test_exporter_import_has_no_io_or_service_start(self):
        with patch("urllib.request.urlopen", side_effect=AssertionError("network access")), \
                patch("builtins.open", side_effect=AssertionError("runtime file access")), \
                patch("threading.Thread.start", side_effect=AssertionError("thread started")), \
                patch("http.server.HTTPServer", side_effect=AssertionError("server started")):
            exporter = runpy.run_path(str(HERE / "buildkite-builds-exporter.py"))
        self.assertTrue(callable(exporter["api"]))
        self.assertEqual("127.0.0.1:9109", exporter["LISTEN"])

    def test_historical_generator_differs_only_by_documented_dashboard_additions(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "dashboard.json"
            # The verbatim generator always checks live queries. Stub only that
            # transport here; this checks generation, not PromQL evaluation.
            def query(url, timeout):
                self.assertTrue(url.startswith("http://127.0.0.1:9090/api/v1/query?"))
                self.assertEqual(20, timeout)
                return io.StringIO('{"data":{"result":[]}}')

            with patch("urllib.request.urlopen", side_effect=query) as requests, \
                    patch.object(sys, "argv", ["make-dashboard.py", str(output)]), \
                    contextlib.redirect_stdout(io.StringIO()):
                generated = runpy.run_path(str(HERE / "make-dashboard.py"))
            self.assertGreater(requests.call_count, 0)
            self.assertEqual(len(generated["exprs"]), requests.call_count)
            normalized = json.loads(normalize_dashboard(json.loads(output.read_text()), "buildkite-pipelines"))
            committed = json.loads((HERE.parent / "grafana/dashboards/buildkite-pipelines.json").read_text())
            # The committed JSON is newer and remains authoritative. Prove the
            # historical generator's exact relationship without overwriting it.
            historical = copy.deepcopy(committed)
            activity = next(p for p in historical["panels"] if p["id"] == 44)
            self.assertEqual("Agent and job activity", activity["title"])
            self.assertEqual({"x": 0, "y": 66, "w": 24, "h": 8}, activity["gridPos"])
            self.assertEqual([
                'sum(buildkite_queues_running_jobs_count{queue=~"$queue"})',
                'sum(buildkite_queues_scheduled_jobs_count{queue=~"$queue"})',
                'sum(buildkite_queues_total_agent_count{queue=~"$queue"})',
            ], [t["expr"] for t in activity["targets"]])
            historical["panels"].remove(activity)
            for panel in historical["panels"]:
                if panel["gridPos"]["y"] > 66:
                    panel["gridPos"]["y"] -= 8
            queue = historical["templating"]["list"].pop()
            self.assertEqual("queue", queue["name"])
            self.assertEqual("label_values(buildkite_queues_total_agent_count, queue)", queue["definition"])
            self.assertEqual(historical, normalized)


class InstallerTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.directory = self.home / "buildkite-metrics"
        self.directory.mkdir()
        self.collector = self.home / "bazel-bin/tools/remote-execution/buildkite-metrics/buildkite-agent-metrics"
        self.collector.parent.mkdir(parents=True)
        self.collector.write_bytes(b"fixture collector\n")
        self.calls = []
        self.run = patch("install.subprocess.run", side_effect=self.bazel).start()
        patch("install.platform.system", return_value="Linux").start()
        patch("install.platform.machine", return_value="x86_64").start()
        self.addCleanup(patch.stopall)

    def bazel(self, args, **kwargs):
        self.calls.append(args)
        self.assertTrue(kwargs["check"])
        self.assertEqual(HERE.parents[2], kwargs["cwd"])
        if args == ["bazel", "info", "bazel-bin"]:
            return type("Result", (), {"stdout": str(self.home / "bazel-bin") + "\n"})()
        self.assertEqual(["bazel", "build", "--remote_download_outputs=toplevel", install.TARGET], args)

    def secrets(self):
        for name in ("api-token", "agent-metrics.env"):
            path = self.directory / name
            path.write_text("test fixture, not a credential\n")
            path.chmod(0o600)

    def test_missing_or_empty_secret_refuses_without_mutation(self):
        for missing in ("api-token", "agent-metrics.env"):
            for empty in (False, True):
                with self.subTest(missing=missing, empty=empty):
                    self.secrets()
                    path = self.directory / missing
                    if empty:
                        path.write_bytes(b"")
                    else:
                        path.unlink()
                    before = {p.name: p.read_bytes() for p in self.directory.iterdir()}
                    with self.assertRaisesRegex(ValueError, missing):
                        install.install(self.home)
                    self.assertEqual(before, {p.name: p.read_bytes() for p in self.directory.iterdir()})
                    self.assertFalse((self.home / ".config").exists())
                    self.run.assert_not_called()

    def test_install_preserves_runtime_files_and_matches_unit_paths(self):
        self.secrets()
        (self.directory / "state.json").write_text('{"fixture":true}\n')
        preserved = {name: (self.directory / name).read_bytes()
                     for name in ("api-token", "agent-metrics.env", "state.json")}
        for _ in range(2):
            with contextlib.redirect_stdout(io.StringIO()) as output:
                install.install(self.home)
            self.assertIn("systemctl --user daemon-reload", output.getvalue())
            for name, contents in preserved.items():
                self.assertEqual(contents, (self.directory / name).read_bytes())
            for name in ("buildkite-builds-exporter.py", "make-dashboard.py"):
                self.assertEqual((HERE / name).read_bytes(), (self.directory / name).read_bytes())
            self.assertEqual(self.collector.read_bytes(), (self.directory / "buildkite-agent-metrics").read_bytes())
            self.assertEqual(0o700, self.directory.stat().st_mode & 0o777)
            for name in ("api-token", "agent-metrics.env"):
                self.assertEqual(0o600, (self.directory / name).stat().st_mode & 0o777)
            for name in install.UNITS:
                unit_path = self.home / ".config/systemd/user" / name
                self.assertEqual((HERE / name).read_bytes(), unit_path.read_bytes())
                self.assertEqual(0o644, unit_path.stat().st_mode & 0o777)
                unit = configparser.ConfigParser(interpolation=None)
                unit.read(unit_path)
                service = unit["Service"]
                for argument in shlex.split(service["ExecStart"]):
                    if argument.startswith("%h/"):
                        installed = Path(argument.replace("%h", str(self.home)))
                        self.assertTrue(installed.is_file(), argument)
                        self.assertTrue(os.access(installed, os.X_OK), argument)
                if "EnvironmentFile" in service:
                    secret = Path(service["EnvironmentFile"].replace("%h", str(self.home)))
                    self.assertEqual(self.directory / "agent-metrics.env", secret)
                    self.assertTrue(secret.is_file())
                self.assertEqual("always", service["Restart"])
                self.assertEqual("default.target", unit["Install"]["WantedBy"])
        self.assertEqual(4, len(self.calls))

    def test_build_failure_leaves_installation_untouched(self):
        self.secrets()
        existing = self.directory / "buildkite-agent-metrics"
        existing.write_bytes(b"old collector")
        self.run.side_effect = install.subprocess.CalledProcessError(1, "bazel build")
        with self.assertRaises(install.subprocess.CalledProcessError):
            install.install(self.home)
        self.assertEqual(b"old collector", existing.read_bytes())
        self.assertFalse((self.home / ".config").exists())

    def test_wrong_platform_refuses_before_build(self):
        self.secrets()
        with patch("install.platform.machine", return_value="aarch64"):
            with self.assertRaisesRegex(ValueError, "Linux x86_64"):
                install.install(self.home)
        self.run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
