"""Validate the real exports and exercise publishing without host access."""

import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

HERE = Path(__file__).resolve().parent
sys.path.append(str(HERE.parent))

import install
from validate import (
    DASHBOARDS,
    PROVIDER,
    assert_sorted_keys,
    canonical,
    load_bundle,
    normalize_dashboard,
    parse,
    resolve_normalize_target,
    validate_bundle,
)


NATIVELINK_DASHBOARDS = ("nativelink-overview.json", "nativelink-workers.json")
COMPACT_DURATION_DASHBOARDS = ("buildkite-pipelines.json", *NATIVELINK_DASHBOARDS)
BUILDKITE_COMPACT_SECONDS_PANELS = {4, 14, 15, 16, 19, 20, 25, 28, 29, 34, 38, 40}
BUILDKITE_DURATION_TIMESERIES_PANELS = {19, 20, 28, 29, 34, 38}
# Compact `s` rescales values below 1s to ms/µs, so 0.4s reads as 400 ms.
# Time-series omit `decimals` so Grafana picks tick precision (for example
# 1.5 min). Stat panels keep `decimals: 0`.
NATIVELINK_COMPACT_SECONDS_PANELS = {
    "nativelink-overview.json": {123, 127, 133, 138, 153},
    "nativelink-workers.json": {7, 8, 9, 10, 11, 13, 25, 26, 29, 31, 32, 60},
}
NATIVELINK_COMPACT_SECONDS_STAT_PANELS = {
    "nativelink-overview.json": {127, 133, 153},
    "nativelink-workers.json": {25, 26, 31},
}


def _walk_field_units(value, path, visit):
    """Visit each panel's default unit and unit overrides, including collapsed rows."""
    if isinstance(value, dict):
        if "fieldConfig" in value:
            config = value["fieldConfig"]
            defaults = config.get("defaults", {})
            visit(path, defaults.get("unit"), defaults)
            for index, override in enumerate(config.get("overrides", [])):
                properties = {p["id"]: p["value"] for p in override["properties"]}
                effective = {**defaults, **properties}
                visit(f"{path}.overrides[{index}]", effective.get("unit"), effective)
        for key, child in value.items():
            _walk_field_units(child, f"{path}.{key}", visit)
    elif isinstance(value, list):
        for index, child in enumerate(value):
            _walk_field_units(child, f"{path}[{index}]", visit)


def assert_compound_duration_units(value, path):
    """fseventsd duration panels keep compound units with one decimal."""

    def visit(field_path, unit, field):
        if unit in {"ns", "µs", "ms", "s", "m", "h", "d"}:
            raise AssertionError(f"{field_path}: decimal duration unit {unit}; use a compound duration unit")
        if unit in {"dtdurations", "dtdurationms"} and field.get("decimals") != 1:
            raise AssertionError(f"{field_path}: compound duration unit requires decimals: 1")

    _walk_field_units(value, path, visit)


def assert_compact_duration_units(value, path):
    """NativeLink and Buildkite duration panels must not use Grafana compound duration units."""

    def visit(field_path, unit, _field):
        if unit in {"dtdurations", "dtdurationms"}:
            raise AssertionError(f"{field_path}: compound duration unit {unit}; use compact s")

    _walk_field_units(value, path, visit)


class DashboardsTest(unittest.TestCase):
    def setUp(self):
        self.bundle = load_bundle(HERE)

    def test_duration_units_are_compound(self):
        for name in DASHBOARDS:
            with self.subTest(dashboard=name):
                if name in COMPACT_DURATION_DASHBOARDS:
                    assert_compact_duration_units(self.bundle[name], name)
                else:
                    assert_compound_duration_units(self.bundle[name], name)
        overview = self.bundle["nativelink-overview.json"]["panels"]
        drain = next(p for p in overview if p.get("title") == "Queue drain time")
        # The query returns minutes; convert only the displayed field to seconds.
        # Compact `s` rescales values below 1s to ms/µs, so decimals: 0 shows
        # 400 ms rather than 0 s. Tenths of a second are not useful on this panel.
        self.assertEqual("s", drain["fieldConfig"]["defaults"]["unit"])
        self.assertEqual(0, drain["fieldConfig"]["defaults"]["decimals"])
        self.assertEqual("area", drain["options"]["graphMode"])
        self.assertEqual([{
            "id": "calculateField",
            "options": {
                "alias": "Drain time",
                "binary": {
                    "left": {"matcher": {"id": "byName", "options": "Drain time"}},
                    "operator": "*",
                    "right": {"fixed": "60"},
                },
                "mode": "binary",
                "replaceFields": True,
            },
        }], drain["transformations"])
        latency = next(p for p in overview if p["id"] == 150)
        self.assertEqual("ms", latency["fieldConfig"]["defaults"]["unit"])
        probe = next(p for p in overview if p["id"] == 144)
        self.assertEqual("s", probe["fieldConfig"]["defaults"]["unit"])
        for panel in (latency, probe):
            self.assertNotIn("decimals", panel["fieldConfig"]["defaults"])

    def test_nativelink_duration_panels_use_compact_seconds(self):
        for name, panel_ids in NATIVELINK_COMPACT_SECONDS_PANELS.items():
            panels = self.bundle[name]["panels"]
            for panel_id in panel_ids:
                with self.subTest(dashboard=name, panel_id=panel_id):
                    panel = next(p for p in panels if p["id"] == panel_id)
                    defaults = panel["fieldConfig"]["defaults"]
                    self.assertEqual("s", defaults["unit"])
                    if panel_id in NATIVELINK_COMPACT_SECONDS_STAT_PANELS[name]:
                        self.assertEqual(0, defaults["decimals"])
                    else:
                        self.assertNotIn("decimals", defaults)

    def test_buildkite_duration_panels_use_compact_seconds(self):
        panels = self.bundle["buildkite-pipelines.json"]["panels"]
        for panel_id in BUILDKITE_COMPACT_SECONDS_PANELS:
            with self.subTest(panel_id=panel_id):
                panel = next(p for p in panels if p["id"] == panel_id)
                defaults = panel["fieldConfig"]["defaults"]
                self.assertEqual("s", defaults["unit"])
                self.assertEqual(1, defaults["decimals"])
                if panel_id in BUILDKITE_DURATION_TIMESERIES_PANELS:
                    self.assertEqual("bottom", panel["options"]["legend"]["placement"])
        recent = next(p for p in panels if p["id"] == 9)
        took = next(o for o in recent["fieldConfig"]["overrides"] if o["matcher"]["options"] == "Took")
        props = {p["id"]: p["value"] for p in took["properties"]}
        self.assertEqual("s", props["unit"])
        self.assertEqual(1, props["decimals"])

    def test_sub_millisecond_histogram_durations_use_compact_seconds(self):
        # Compact `s` already labels 0.4s as 400 ms and 500µs as 500 µs, so the
        # old <1 ms range mapping would hide the scale Grafana already provides.
        for name, panel_ids in (
            ("nativelink-overview.json", (123,)),
            ("nativelink-workers.json", (9, 10, 11)),
        ):
            for panel_id in panel_ids:
                with self.subTest(dashboard=name, panel_id=panel_id):
                    panel = next(p for p in self.bundle[name]["panels"] if p["id"] == panel_id)
                    defaults = panel["fieldConfig"]["defaults"]
                    self.assertEqual("s", defaults["unit"])
                    self.assertNotIn("decimals", defaults)
                    self.assertNotIn("mappings", defaults)

    def test_decimal_duration_regressions_are_rejected(self):
        for unit in ("s", "m", "ms"):
            for config in (
                {"defaults": {"unit": unit}},
                {"overrides": [{"properties": [{"id": "unit", "value": unit}]}]},
            ):
                with self.subTest(unit=unit, config=config):
                    panel = {"panels": [{"fieldConfig": config}]}
                    with self.assertRaisesRegex(AssertionError, "decimal duration unit"):
                        assert_compound_duration_units(panel, "nested row")

    def test_compound_duration_precision_is_required(self):
        for unit in ("dtdurations", "dtdurationms"):
            for decimals in (None, 0, 2):
                for config in (
                    {"defaults": {"unit": unit, "decimals": decimals}},
                    {"defaults": {"decimals": 0}, "overrides": [{"properties": [
                        {"id": "unit", "value": unit},
                        {"id": "decimals", "value": decimals},
                    ]}]},
                ):
                    with self.subTest(unit=unit, decimals=decimals, config=config):
                        with self.assertRaisesRegex(AssertionError, "requires decimals: 1"):
                            assert_compound_duration_units({"fieldConfig": config}, "test")
            # An override that changes only decimals still inherits the default unit.
            decimals_only = {
                "defaults": {"unit": unit, "decimals": 1},
                "overrides": [{"properties": [{"id": "decimals", "value": 0}]}],
            }
            with self.subTest(unit=unit, config=decimals_only):
                with self.assertRaisesRegex(AssertionError, "requires decimals: 1"):
                    assert_compound_duration_units({"fieldConfig": decimals_only}, "test")

    def test_compact_duration_dashboards_ban_compound_units_including_nested_rows(self):
        for unit in ("dtdurations", "dtdurationms"):
            for config in (
                {"defaults": {"unit": unit, "decimals": 1}},
                {"overrides": [{"properties": [{"id": "unit", "value": unit}]}]},
            ):
                with self.subTest(unit=unit, config=config):
                    panel = {"fieldConfig": config}
                    with self.assertRaisesRegex(AssertionError, "compound duration unit"):
                        assert_compact_duration_units({"panels": [panel]}, "nativelink-overview.json")
                    nested = {"panels": [{"type": "row", "collapsed": True, "panels": [panel]}]}
                    with self.assertRaisesRegex(AssertionError, "compound duration unit"):
                        assert_compact_duration_units(nested, "nativelink-workers.json")
        for unit in ("s", "ms"):
            panel = {"fieldConfig": {"defaults": {"unit": unit}}}
            assert_compact_duration_units({"panels": [panel]}, "buildkite-pipelines.json")

    def test_compound_duration_rule_covers_fseventsd_dashboard(self):
        for name in DASHBOARDS:
            if name in COMPACT_DURATION_DASHBOARDS:
                continue
            for panel_id in (144, 150, 153, 999):
                for unit in ("s", "ms", "m"):
                    panel = {"id": panel_id, "fieldConfig": {"defaults": {"unit": unit}}}
                    with self.subTest(dashboard=name, panel_id=panel_id, unit=unit):
                        with self.assertRaisesRegex(AssertionError, "decimal duration unit"):
                            assert_compound_duration_units({"panels": [panel]}, name)

    def test_live_exports_and_queue_time(self):
        counts = [len(self.bundle[name]["panels"]) for name in DASHBOARDS]
        self.assertEqual([44, 31, 51, 57], counts)
        overview = self.bundle["nativelink-overview.json"]["panels"]
        workers = self.bundle["nativelink-workers.json"]["panels"]
        titles = [p.get("title") for p in overview]
        self.assertIn("Hub health", titles)
        self.assertIn("Cache eviction", titles)
        self.assertIn("Actions completed / min", titles)
        self.assertIn("Queue drain time", titles)
        self.assertEqual(
            ["Hub uptime", "Hub restarts (24h)", "OOM kills on headcrash (24h)", "Hub unit state"],
            [p.get("title") for p in overview if p.get("title") in {
                "Hub uptime", "Hub restarts (24h)", "OOM kills on headcrash (24h)", "Hub unit state",
            }],
        )
        annotations = [a.get("name") for a in self.bundle["nativelink-overview.json"].get("annotations", {}).get("list", [])]
        self.assertIn("Hub restart", annotations)
        self.assertIn("OOM kill on headcrash", annotations)
        panel = next(p for p in overview if p.get("title") == "Queue time")
        self.assertEqual(["p50", "p90", "p99", "mean", "oldest queued"], [t["legendFormat"] for t in panel["targets"]])
        self.assertIn("nativelink_execution_queue_time_seconds", panel["targets"][0]["expr"])
        self.assertEqual("max(nativelink_scheduler_queue_oldest_age_seconds)", panel["targets"][-1]["expr"])
        eviction = next(p for p in overview if p.get("title") == "Evicted in the last hour")
        self.assertTrue(any("nativelink_hub_cas_evicted_bytes_total" in t["expr"] for t in eviction["targets"]))
        node_exprs = [
            t["expr"]
            for p in workers
            for t in p.get("targets") or []
            if isinstance(t, dict) and "node_" in t.get("expr", "")
        ]
        self.assertEqual(15, len(node_exprs))
        for expr in node_exprs:
            # Fleet panels group by (instance, platform); the hub panels by (instance) alone.
            self.assertRegex(expr, r"by \(instance(, platform)?\)")
            self.assertNotIn("without", expr)

    def test_bad_panels(self):
        mutations = {
            "duplicate id": lambda p: p[1].update(id=p[0]["id"]),
            "overlap": lambda p: p[1].update(gridPos=p[0]["gridPos"]),
            "missing datasource": lambda p: p[0].pop("datasource"),
            "empty datasource": lambda p: p[0].update(datasource={}),
            "outside grid": lambda p: p[0]["gridPos"].update(w=25),
            "negative position": lambda p: p[0]["gridPos"].update(y=-1),
            "zero height": lambda p: p[0]["gridPos"].update(h=0),
        }
        for name, mutation in mutations.items():
            with self.subTest(name=name):
                bundle = copy.deepcopy(self.bundle)
                mutation(bundle[DASHBOARDS[0]]["panels"])
                with self.assertRaises(ValueError):
                    validate_bundle(bundle)

    def test_nested_ids_and_overlaps(self):
        panels = self.bundle[DASHBOARDS[0]]["panels"]
        row = next(p for p in panels if p["type"] == "row")
        row["panels"] = [copy.deepcopy(panels[0])]
        with self.assertRaisesRegex(ValueError, "duplicate panel"):
            validate_bundle(self.bundle)
        row["panels"][0]["id"] = 1000
        row["panels"].append(copy.deepcopy(row["panels"][0]))
        row["panels"][1]["id"] = 1001
        with self.assertRaisesRegex(ValueError, "overlap"):
            validate_bundle(self.bundle)

    def test_publication_boundary(self):
        mutations = [
            lambda b: b.update({"../outside.json": {}}),
            lambda b: b.pop(DASHBOARDS[1]),
            lambda b: b[DASHBOARDS[0]].update(uid="another-dashboard"),
            lambda b: b[DASHBOARDS[0]].update(id=1),
            lambda b: b[DASHBOARDS[0]].update(version=12),
            lambda b: b.update({PROVIDER: b[PROVIDER].replace("allowUiUpdates: false", "allowUiUpdates: true")}),
            lambda b: b.update({PROVIDER: b[PROVIDER].replace('folder: "NativeLink"', 'folder: "Other"')}),
            lambda b: b.update({PROVIDER: b[PROVIDER].replace("/etc/grafana/nativelink-dashboards", "/var/lib/grafana/dashboards")}),
        ]
        for mutation in mutations:
            with self.subTest(mutation=mutation):
                bundle = copy.deepcopy(self.bundle)
                mutation(bundle)
                with self.assertRaises(ValueError):
                    validate_bundle(bundle)

    def test_committed_dashboards_are_normalised(self):
        for name in DASHBOARDS:
            with self.subTest(name=name):
                text = (HERE / "dashboards" / name).read_text()
                parsed = parse(text)
                self.assertNotIn("id", parsed)
                self.assertNotIn("version", parsed)
                self.assertNotIn("iteration", parsed)
                self.assertNotIn("pluginVersion", parsed)
                assert_sorted_keys(parsed, name)
                normalised = parse(normalize_dashboard(copy.deepcopy(parsed), Path(name).stem))
                self.assertEqual(normalised, parsed)

    def test_unsorted_keys_are_rejected(self):
        with self.assertRaisesRegex(ValueError, "not sorted"):
            assert_sorted_keys({"b": 1, "a": 1}, "bad.json")
        assert_sorted_keys({"a": 1, "b": {"c": 1, "d": 1}}, "ok.json")

    def test_json_and_canonical_format(self):
        for text in ('{"broken":', '{"a": 1, "a": 2}'):
            with self.assertRaises(ValueError):
                parse(text)
        with self.assertRaises(ValueError):
            canonical({"number": float("nan")})

    def test_normalize_raw_export(self):
        raw = {
            "version": 42,
            "id": 7,
            "title": "NativeLink Overview",
            "uid": "nativelink-overview",
            "panels": [
                {
                    "type": "row",
                    "title": "Section",
                    "id": 1,
                    "gridPos": {"x": 0, "y": 0, "w": 24, "h": 1},
                    "panels": [
                        {
                            "type": "text",
                            "title": "Notes",
                            "id": 2,
                            "gridPos": {"x": 0, "y": 1, "w": 12, "h": 2},
                        }
                    ],
                },
                {
                    "type": "timeseries",
                    "title": "Queue time",
                    "id": 3,
                    "datasource": {"type": "prometheus", "uid": "PBFA97CFB590B2093"},
                    "gridPos": {"x": 0, "y": 3, "w": 12, "h": 8},
                    "pluginVersion": "10.3.0",
                    "targets": [
                        {
                            "refId": "A",
                            "expr": "up",
                            "datasource": {"type": "prometheus", "uid": "PBFA97CFB590B2093"},
                        }
                    ],
                },
            ],
        }
        # Dump with sort_keys=False to simulate an unsorted Grafana export.
        raw_text = json.dumps(raw, indent=2, sort_keys=False)
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / "nativelink-overview.json"
            result = subprocess.run(
                [sys.executable, str(HERE / "validate.py"), "--normalize", str(target)],
                input=raw_text,
                text=True,
                capture_output=True,
            )
            self.assertEqual(0, result.returncode, result.stderr)
            self.assertIn(str(target.resolve()), result.stdout)
            self.assertIn("bin/checkleft fix", result.stdout)
            normalized = parse(target.read_text())
            builtin = {"type": "grafana", "uid": "-- Grafana --"}
            expected = copy.deepcopy(raw)
            expected.pop("id")
            expected.pop("version")
            expected["panels"][0]["datasource"] = builtin
            expected["panels"][0]["panels"][0]["datasource"] = builtin
            expected["panels"][1].pop("pluginVersion")
            expected["panels"][1]["targets"][0].pop("datasource")
            self.assertEqual(expected, normalized)
            self.assertNotIn("datasource", normalized["panels"][1]["targets"][0])
            self.assertNotIn("pluginVersion", normalized["panels"][1])

            noisy = copy.deepcopy(raw)
            noisy["uid"] = "buildkite-pipelines"
            noisy["panels"][0]["collapsed"] = False
            noisy["panels"][0]["panels"] = []
            noisy["panels"][1]["legendFormat"] = ""
            noisy["panels"][1]["fieldConfig"] = {"defaults": {}, "overrides": []}
            noisy_target = Path(tmp) / "buildkite-pipelines.json"
            noisy_result = subprocess.run(
                [sys.executable, str(HERE / "validate.py"), "--normalize", str(noisy_target)],
                input=json.dumps(noisy),
                text=True,
                capture_output=True,
            )
            self.assertEqual(0, noisy_result.returncode, noisy_result.stderr)
            cleaned = parse(noisy_target.read_text())
            self.assertNotIn("collapsed", cleaned["panels"][0])
            self.assertNotIn("panels", cleaned["panels"][0])
            self.assertNotIn("legendFormat", cleaned["panels"][1])
            self.assertNotIn("fieldConfig", cleaned["panels"][1])

            # Metric panels without a datasource must still fail without writing.
            bad = copy.deepcopy(raw)
            bad["panels"][1].pop("datasource")
            bad_target = Path(tmp) / "nativelink-workers.json"
            bad_result = subprocess.run(
                [sys.executable, str(HERE / "validate.py"), "--normalize", str(bad_target)],
                input=json.dumps(bad),
                text=True,
                capture_output=True,
            )
            self.assertNotEqual(0, bad_result.returncode)
            self.assertFalse(bad_target.exists())

    def test_normalize_preserves_semantic_empty_values(self):
        dashboard = {
            "title": "Semantic Empty",
            "uid": "nativelink-overview",
            "panels": [
                {
                    "type": "row",
                    "title": "Collapsed empty row",
                    "id": 1,
                    "collapsed": True,
                    "panels": [],
                    "gridPos": {"x": 0, "y": 0, "w": 24, "h": 1},
                },
                {
                    "type": "stat",
                    "title": "Stat",
                    "id": 2,
                    "datasource": {"type": "prometheus", "uid": "PBFA97CFB590B2093"},
                    "gridPos": {"x": 0, "y": 1, "w": 12, "h": 4},
                    "options": {
                        "legend": {"calcs": []},
                        "reduceOptions": {"calcs": [], "fields": ""},
                    },
                    "targets": [{"refId": "A", "expr": "", "legendFormat": ""}],
                },
            ],
        }
        normalised = parse(normalize_dashboard(copy.deepcopy(dashboard), "nativelink-overview"))
        row, stat = normalised["panels"]
        # Collapsed rows keep their explicit panels array.
        self.assertEqual([], row["panels"])
        # reduceOptions.calcs: [] and expr: "" are meaningful and must survive.
        self.assertEqual([], stat["options"]["reduceOptions"]["calcs"])
        self.assertEqual("", stat["targets"][0]["expr"])
        # Known-default empty keys are still pruned.
        self.assertNotIn("calcs", stat["options"]["legend"])
        self.assertNotIn("fields", stat["options"]["reduceOptions"])
        self.assertNotIn("legendFormat", stat["targets"][0])

    def test_normalize_target_resolution(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dashboards_dir = root / "dashboards"
            dashboards_dir.mkdir()
            cwd_dir = root / "cwd"
            cwd_dir.mkdir()
            (cwd_dir / DASHBOARDS[0]).write_text("{}")

            old_cwd = Path.cwd()
            os.chdir(cwd_dir)
            try:
                resolved = resolve_normalize_target(DASHBOARDS[0], dashboards_dir=dashboards_dir)
                self.assertEqual((dashboards_dir / DASHBOARDS[0]).resolve(), resolved)
                explicit = cwd_dir / DASHBOARDS[0]
                self.assertEqual(explicit.resolve(), resolve_normalize_target(str(explicit), dashboards_dir=dashboards_dir))
            finally:
                os.chdir(old_cwd)

            with self.assertRaises(ValueError):
                resolve_normalize_target("other.json", dashboards_dir=dashboards_dir)

    def test_pipeline_force_matches_pipeline_without_if_changed(self):
        pipeline_lines = (HERE / "pipeline.yml").read_text().splitlines()
        force_text = (HERE / "pipeline-force.yml").read_text()
        filtered = []
        skip_block = False
        for line in pipeline_lines:
            if line.startswith("    if_changed:"):
                skip_block = True
                continue
            if skip_block:
                if line.startswith("      ") or not line.strip():
                    continue
                skip_block = False
            filtered.append(line)
        self.assertEqual("\n".join(filtered) + "\n", force_text)
        self.assertNotIn("if_changed", force_text)
        self.assertIn('queue: "nativelink-grafana"', force_text)
        self.assertIn("concurrency: 1", force_text)
        self.assertIn('if: build.branch == "main" && build.pull_request.id == null', force_text)


class PublisherTest(unittest.TestCase):
    def setUp(self):
        self.bundle = load_bundle(HERE)
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.directory = self.root / "dashboards"
        self.directory.mkdir()
        self.provider = self.root / PROVIDER
        # macOS temporary files inherit the directory's group, which can differ
        # from the process's primary group. Match it while chown is mocked.
        self.owner = (os.getuid(), self.directory.stat().st_gid)
        self.restart = Mock()
        # The test is unprivileged; record ownership requests instead of chown.
        self.chown = patch("install.os.fchown").start()
        self.addCleanup(patch.stopall)

    def publish(self):
        install.publish(self.bundle, self.directory, self.provider, self.owner, self.restart)

    def test_repeat_publish_preserves_unrelated_files_and_dashboard_mtime(self):
        unrelated = self.directory / "unrelated.json"
        unrelated.write_text("untouched")
        self.publish()
        mtimes = [(self.directory / name).stat().st_mtime_ns for name in DASHBOARDS]
        self.publish()
        self.assertEqual(mtimes, [(self.directory / name).stat().st_mtime_ns for name in DASHBOARDS])
        self.restart.assert_called_once_with()
        self.assertEqual("untouched", unrelated.read_text())
        for name in DASHBOARDS:
            self.assertEqual(self.bundle[name], parse((self.directory / name).read_text()))
            self.assertEqual(0o644, (self.directory / name).stat().st_mode & 0o777)
        self.chown.assert_any_call(unittest.mock.ANY, *self.owner)
        self.chown.assert_any_call(unittest.mock.ANY, 0, self.owner[1])
        self.bundle[DASHBOARDS[0]]["title"] = "Updated title"
        self.publish()
        self.restart.assert_called_once_with()

    def test_failed_restart_is_retried(self):
        self.restart.side_effect = OSError("service failed")
        with self.assertRaises(OSError):
            self.publish()
        self.assertTrue((self.directory / ".reload-required").exists())
        self.restart.side_effect = None
        self.publish()
        self.assertEqual(2, self.restart.call_count)
        self.assertFalse((self.directory / ".reload-required").exists())

    def test_invalid_bundle_writes_nothing(self):
        self.bundle["outside.json"] = {}
        with self.assertRaises(ValueError):
            self.publish()
        self.assertEqual([], list(self.directory.iterdir()))
        self.assertFalse(self.provider.exists())
        self.restart.assert_not_called()

    def test_symlink_and_write_failure(self):
        target = self.root / "outside"
        target.write_text("untouched")
        (self.directory / DASHBOARDS[0]).symlink_to(target)
        with self.assertRaisesRegex(ValueError, "symlink"):
            self.publish()
        self.assertEqual("untouched", target.read_text())
        (self.directory / DASHBOARDS[0]).unlink()
        with patch("install.os.replace", side_effect=OSError("disk full")):
            with self.assertRaises(OSError):
                self.publish()
        self.assertEqual([], list(self.directory.iterdir()))
        self.restart.assert_not_called()

    def test_ci_guards_and_error_propagation(self):
        def stub(name, body):
            path = self.root / name
            path.write_text("#!/bin/bash\n" + body + "\n")
            path.chmod(0o755)

        stub("hostname", "echo headcrash")
        stub("git", "exit 0")
        stub("sudo", 'cat >/dev/null; echo "sudo called"; exit 23')
        # Pin the skip branch: headcrash has the real helper at the default
        # path, and linux-sandbox still sees /usr/local. Without this, the
        # script tries to run prometheus/validate.py from runfiles that this
        # test does not provide.
        env = dict(
            os.environ,
            PATH=f"{self.root}:{os.environ['PATH']}",
            BUILDKITE="true",
            BUILDKITE_BRANCH="main",
            BUILDKITE_PULL_REQUEST="false",
            NATIVELINK_PROMETHEUS_INSTALL=str(self.root / "missing-prometheus-install.py"),
        )

        def run(overrides):
            return subprocess.run(["bash", str(HERE / "publish.sh")], env=dict(env, **overrides), text=True, capture_output=True)

        for overrides in ({"BUILDKITE": ""}, {"BUILDKITE_BRANCH": "feature"}, {"BUILDKITE_PULL_REQUEST": "42"}):
            result = run(overrides)
            self.assertNotEqual(0, result.returncode)
            self.assertNotIn("sudo called", result.stdout)
        result = run({})
        self.assertEqual(23, result.returncode)
        self.assertIn("sudo called", result.stdout)
        stub("git", "exit 1")
        result = run({})
        self.assertNotEqual(0, result.returncode)
        self.assertNotIn("sudo called", result.stdout)

        stub("sudo", 'cat >/dev/null; echo "sudo called"; exit 0')
        stub("git", "exit 0")
        result = run({})
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertIn("sudo called", result.stdout)
        self.assertIn("skipping Prometheus publication", result.stderr)
        self.assertIn("missing-prometheus-install.py", result.stderr)


if __name__ == "__main__":
    unittest.main()
