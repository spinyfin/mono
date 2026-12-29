"""Validate the real exports and exercise publishing without host access."""

import copy
import json
import os
import re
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
    LEGACY_DASHBOARDS,
    PROVIDER,
    assert_sorted_keys,
    canonical,
    load_bundle,
    normalize_dashboard,
    parse,
    resolve_normalize_target,
    validate_bundle,
)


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


def assert_compact_duration_units(value, path):
    """Duration panels must not use Grafana compound duration units."""

    def visit(field_path, unit, _field):
        if unit in {"dtdurations", "dtdurationms"}:
            raise AssertionError(f"{field_path}: compound duration unit {unit}; use compact s")

    _walk_field_units(value, path, visit)


class DashboardsTest(unittest.TestCase):
    def setUp(self):
        self.bundle = load_bundle(HERE)

    def test_overview_stats_query_current_samples(self):
        for panel in self.bundle["nativelink-overview.json"]["panels"]:
            if panel["type"] not in {"stat", "gauge"}:
                continue
            with self.subTest(panel=panel["title"]):
                self.assertEqual(["last"], panel["options"]["reduceOptions"]["calcs"])
                for target in panel["targets"]:
                    self.assertTrue(target["instant"])
                    self.assertFalse(target["range"])
                    self.assertNotIn("$__", target["expr"])

    def test_duration_units_are_compact(self):
        for name in DASHBOARDS:
            with self.subTest(dashboard=name):
                assert_compact_duration_units(self.bundle[name], name)
        overview = self.bundle["nativelink-overview.json"]["panels"]
        drain = next(p for p in overview if p.get("title") == "Queue drain time")
        # The query divides depth by completions per second, so it returns seconds.
        # Compact `s` rescales values below 1s to ms/µs, so decimals: 0 shows
        # 400 ms rather than 0 s. Tenths of a second are not useful on this panel.
        self.assertEqual("s", drain["fieldConfig"]["defaults"]["unit"])
        self.assertEqual(0, drain["fieldConfig"]["defaults"]["decimals"])
        self.assertEqual("none", drain["options"]["graphMode"])
        self.assertNotIn("transformations", drain)
        self.assertNotIn("* 60", drain["targets"][0]["expr"])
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

    def test_fseventsd_duration_fields_use_compact_seconds(self):
        panels = {p["id"]: p for p in self.bundle["mac-fseventsd.json"]["panels"]}
        uptime = panels[8]
        self.assertEqual("s", uptime["fieldConfig"]["defaults"]["unit"])
        self.assertEqual(1, uptime["fieldConfig"]["defaults"]["decimals"])
        self.assertEqual("bottom", uptime["options"]["legend"]["placement"])
        for panel_id, matcher in ((2, "Up for"), (30, "last-check age$")):
            with self.subTest(panel_id=panel_id):
                overrides = panels[panel_id]["fieldConfig"]["overrides"]
                override = next(o for o in overrides if o["matcher"]["options"] == matcher)
                props = {p["id"]: p["value"] for p in override["properties"]}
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

    def test_live_exports_and_queue_time(self):
        for name in DASHBOARDS:
            panels = self.bundle[name]["panels"]
            self.assertTrue(panels, f"{name} has no panels")
            ids = [p["id"] for p in panels]
            self.assertEqual(len(ids), len(set(ids)), f"{name} has duplicate panel ids")
        overview = self.bundle["nativelink-overview.json"]["panels"]
        workers = self.bundle["nativelink-workers.json"]["panels"]
        titles = [p.get("title") for p in overview]
        self.assertIn("Hub health", titles)
        self.assertIn("Hub release version & drift", titles)
        self.assertIn("Store occupancy and removals", titles)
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
        self.assertEqual(["{{platform}} " + label for label in ("p50", "p90", "p99", "mean", "oldest queued")], [t["legendFormat"] for t in panel["targets"]])
        self.assertIn("nativelink_workload_queue_wait_seconds", panel["targets"][0]["expr"])
        self.assertIn("max by (platform) (nativelink_workload_queue_oldest_age_seconds)", panel["targets"][-1]["expr"])
        eviction = next(p for p in overview if p.get("title") == "LRU eviction bytes")
        self.assertTrue(any('nativelink_hub_store_event_bytes_total{reason="lru"}' in t["expr"] for t in eviction["targets"]))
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

    def test_removal_queries_use_native_causes_and_ages(self):
        panels = self.bundle["nativelink-overview.json"]["panels"]
        for panel in panels:
            for target in panel.get("targets", []):
                self.assertNotRegex(target.get("expr", ""), r"nativelink_hub_cas_(evicted|oldest|inserted|content|scan)")
        age = next(p for p in panels if p.get("title") == "Age at LRU eviction")
        for target in age["targets"]:
            self.assertIn("histogram_quantile", target["expr"])
            self.assertIn("by (cache_type,since,le)", target["expr"])
            self.assertIn("nativelink_hub_store_lru_age_seconds_bucket", target["expr"])
        other = next(p for p in panels if p.get("title") == "Replacements, duplicates and other removals")
        expression = other["targets"][0]["expr"]
        self.assertIn("generation_race", expression)
        self.assertIn("byte_identical", expression)
        self.assertNotIn('reason="lru"', expression)

    def test_store_lookup_queries_keep_stores_apart(self):
        """A hit rate summed over stores would hide which one is missing."""
        exprs = [
            target["expr"]
            for panel in self.bundle["nativelink-overview.json"]["panels"]
            for target in panel.get("targets", [])
            if re.search(r"nativelink_hub_store_(lookups|served_bytes)_total", target.get("expr", ""))
        ]
        self.assertTrue(exprs)
        for expr in exprs:
            sums = re.findall(r"\bsum\b(?: by \(([^)]*)\))?", expr)
            self.assertTrue(sums, expr)
            for labels in sums:
                self.assertIn("cache_type", labels, expr)

    def test_cap_percentage_denominator_is_aggregated(self):
        panels = self.bundle["nativelink-overview.json"]["panels"]
        panel = next(p for p in panels if p.get("title") == "/mnt/cache used (%)")
        cap = next(t for t in panel["targets"] if t["refId"] == "B")["expr"]
        # An aggregated numerator has no labels, so the denominator must be aggregated too.
        self.assertIn("sum(nativelink_hub_store_cap_bytes", cap)
        self.assertRegex(cap, r"/ (max|min|sum|avg)\(nativelink_hub_cache_filesystem_bytes\)")
        self.assertIn("CAS+AC", next(t for t in panel["targets"] if t["refId"] == "B")["legendFormat"])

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
            lambda b: (b.pop(DASHBOARDS[0]), b.pop(DASHBOARDS[1])),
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

    def test_legacy_and_full_bundles_are_accepted(self):
        full = load_bundle(HERE)
        validate_bundle(full)
        self.assertIn("repositories.json", full)
        legacy = {name: full[name] for name in (*LEGACY_DASHBOARDS, PROVIDER)}
        validate_bundle(legacy)
        incomplete = {name: full[name] for name in (*LEGACY_DASHBOARDS[:3], PROVIDER)}
        with self.assertRaises(ValueError):
            validate_bundle(incomplete)

    def test_bundle_cli_keeps_four_and_bundle_all_adds_repositories(self):
        four = subprocess.run(
            [sys.executable, str(HERE / "validate.py"), "--bundle"],
            capture_output=True, text=True,
        )
        self.assertEqual(0, four.returncode, four.stderr)
        four_bundle = parse(four.stdout)
        self.assertEqual(set(four_bundle), {*LEGACY_DASHBOARDS, PROVIDER})
        all_out = subprocess.run(
            [sys.executable, str(HERE / "validate.py"), "--bundle-all"],
            capture_output=True, text=True,
        )
        self.assertEqual(0, all_out.returncode, all_out.stderr)
        all_bundle = parse(all_out.stdout)
        self.assertEqual(set(all_bundle), {*DASHBOARDS, PROVIDER})

    def test_repositories_dashboard_repeats_from_data(self):
        dash = self.bundle["repositories.json"]
        self.assertEqual("Repositories", dash["title"])
        self.assertEqual("repositories", dash["uid"])
        self.assertEqual("now-1y", dash["time"]["from"])
        variables = dash["templating"]["list"]
        self.assertEqual(["repo"], [v["name"] for v in variables])
        self.assertEqual(2, variables[0]["hide"])
        self.assertTrue(variables[0]["includeAll"])
        self.assertIn("label_values(repo_code_lines, repo)", str(variables[0]["query"]))
        line_titles = {"Code lines", "Current", "Change"}
        exprs = [
            t["expr"]
            for p in dash["panels"]
            if p.get("title") in line_titles
            for t in p.get("targets") or []
        ]
        self.assertTrue(exprs)
        for expr in exprs:
            self.assertIn("last_over_time", expr)
            self.assertIn("repo_code_lines", expr)
        row = next(p for p in dash["panels"] if p["type"] == "row")
        self.assertEqual("repo", row["repeat"])
        metric_uids = {
            (p.get("datasource") or {}).get("uid")
            for p in dash["panels"]
            if p["type"] != "row"
        }
        self.assertEqual({"repo-metrics"}, metric_uids)
        titles = [p.get("title") for p in dash["panels"]]
        self.assertIn("Code lines", titles)
        self.assertIn("Current", titles)
        self.assertIn("Change", titles)
        self.assertIn("Last counted", titles)
        change = next(p for p in dash["panels"] if p.get("title") == "Change")
        self.assertEqual(["diff"], change["options"]["reduceOptions"]["calcs"])
        age = next(p for p in dash["panels"] if p.get("title") == "Last counted")
        self.assertIn("repo_code_counted_timestamp_seconds", age["targets"][0]["expr"])
        self.assertEqual("s", age["fieldConfig"]["defaults"]["unit"])
        steps = age["fieldConfig"]["defaults"]["thresholds"]["steps"]
        self.assertEqual(172800, steps[-1]["value"])
        yaml_text = (HERE / "provisioning/datasources/repo-metrics.yaml").read_text()
        self.assertIn("uid: repo-metrics", yaml_text)
        self.assertIn("url: http://127.0.0.1:9091", yaml_text)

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

    def test_pipeline_publish_reports_commit_status(self):
        for name in ("pipeline.yml", "pipeline-force.yml"):
            text = (HERE / name).read_text()
            self.assertIn(
                'notify:\n'
                '      - github_commit_status:\n'
                '          context: "buildkite/mono/publish-nativelink-grafana"',
                text,
            )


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

    def test_legacy_bundle_does_not_write_repositories(self):
        legacy = {name: self.bundle[name] for name in (*LEGACY_DASHBOARDS, PROVIDER)}
        install.publish(legacy, self.directory, self.provider, self.owner, self.restart)
        self.assertFalse((self.directory / "repositories.json").exists())
        for name in LEGACY_DASHBOARDS:
            self.assertTrue((self.directory / name).is_file())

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

        count = self.root / "sudo-count"
        stub("sudo", f"""
n=$(cat {count} 2>/dev/null || echo 0)
n=$((n+1))
echo "$n" > {count}
cat >/dev/null
echo "sudo called $n"
if [ "$n" -eq 1 ]; then exit 0; fi
echo "ValueError: publication must contain exactly the provisioned dashboards and provider" >&2
exit 1
""")
        result = run({})
        self.assertEqual(0, result.returncode, result.stderr)
        self.assertIn("sudo called 1", result.stdout)
        self.assertIn("rejected the full dashboard bundle", result.stderr)

        count.write_text("0\n")
        stub("sudo", f"""
n=$(cat {count} 2>/dev/null || echo 0)
n=$((n+1))
echo "$n" > {count}
cat >/dev/null
echo "sudo called $n"
if [ "$n" -eq 1 ]; then exit 0; fi
echo "OSError: disk full" >&2
exit 1
""")
        result = run({})
        self.assertNotEqual(0, result.returncode)
        self.assertIn("disk full", result.stderr)
        self.assertNotIn("rejected the full dashboard bundle", result.stderr)


if __name__ == "__main__":
    unittest.main()
