"""Evaluate committed disk alert PromQL with the pinned promtool via Bazel."""

import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

GRAFANA = Path(__file__).resolve().parents[1] / "grafana"
sys.path.insert(0, str(GRAFANA))
spec = importlib.util.spec_from_file_location("preview", GRAFANA / "preview-volume-alerts.py")
preview = importlib.util.module_from_spec(spec)
spec.loader.exec_module(preview)


def rule(uid):
    text = (GRAFANA / "alerting/nativelink-volumes.yaml").read_text()
    block = text.split(f"      - uid: {uid}\n", 1)[1].split("      - uid:", 1)[0]
    # These provisioned rules use a single folded PromQL line. Read the
    # committed expression rather than a parallel test-only copy of it.
    expr = re.search(r"              expr: >-\n                ([^\n]+)\n", block)[1]
    return dict(uid=uid, data=[dict(model=dict(expr=expr))])


def labels(**values):
    return "{" + ",".join(f'{key}="{value}"' for key, value in sorted(values.items())) + "}"


def query_test(expr, expected, series=()):
    return dict(interval="30s", input_series=list(series), promql_expr_test=[
        dict(expr=expr, eval_time="0m", exp_samples=expected)])


class DiskAlertTests(unittest.TestCase):
    def workload_expression(self, filename, panel_id, ref="A", projection="target"):
        dashboard = json.loads((GRAFANA / "dashboards" / filename).read_text())
        panel = next(p for p in dashboard["panels"] if p["id"] == panel_id)
        expr = next(t["expr"] for t in panel["targets"] if t["refId"] == ref)
        for variable, value in (("${breakdown}", projection), ("$workload_platform", "macos|linux|unknown"),
                                ("$top_n", "1"), ("$__rate_interval", "10m"), ("$__range", "10m")):
            expr = expr.replace(variable, value)
        return expr

    def test_top_consumers_preserve_slot_totals_and_separate_platforms(self):
        tests = []
        for projection in ("action", "package", "target", "source"):
            expr = self.workload_expression("nativelink-workers.json", 70, projection=projection)
            series = [dict(series=f"nativelink_workload_{projection}_slot_seconds_total" + labels(platform=osf, group=group),
                           values=f"0+{increment}x10") for osf, group, increment in (
                               ("macos", "expensive", 20), ("macos", "small", 3),
                               ("macos", "other", 7), ("linux", "expensive", 50))]
            samples = [dict(labels=labels(platform=osf, group=group), value=value) for osf, group, value in (
                ("macos", "expensive", 200), ("macos", "other", 100),
                ("linux", "expensive", 500), ("linux", "other", 0))]
            tests.append(dict(interval="1m", input_series=series,
                              promql_expr_test=[dict(expr=expr, eval_time="10m", exp_samples=samples)]))
        self.run_promtool(tests)

    def test_platform_with_only_other_slot_time_is_not_dropped_and_idle_groups_are_skipped(self):
        tests = []
        for projection in ("action", "package", "target", "source"):
            expr = self.workload_expression("nativelink-workers.json", 70, projection=projection)
            metric = f"nativelink_workload_{projection}_slot_seconds_total"
            series = [dict(series=metric + labels(platform=osf, group=group), values=values)
                      for osf, group, values in (
                          ("macos", "expensive", "0+20x10"), ("linux", "other", "0+9x10"),
                          ("macos", "idle", "5x10"), ("linux", "idle", "5x10"))]
            samples = [dict(labels=labels(platform=osf, group=group), value=value) for osf, group, value in (
                ("macos", "expensive", 200), ("macos", "other", 0), ("linux", "other", 90))]
            tests.append(dict(interval="1m", input_series=series,
                              promql_expr_test=[dict(expr=expr, eval_time="10m", exp_samples=samples)]))
        self.run_promtool(tests)

    def test_workload_queries_parse_for_each_breakdown_with_no_traffic(self):
        expressions = []
        for projection in ("action", "package", "target", "source"):
            for panel, refs in ((70, "A"), (71, "A"), (72, "AB"), (73, "A")):
                expressions.extend(self.workload_expression("nativelink-workers.json", panel, ref, projection)
                                   for ref in refs)
        expressions.extend(self.workload_expression("nativelink-overview.json", 123, ref) for ref in "ABCDE")
        self.run_promtool([dict(interval="1m", promql_expr_test=[
            dict(expr=expr, eval_time="10m", exp_samples=[]) for expr in expressions])])

    def test_threshold_boundaries_and_missing_monitor_branches(self):
        tests = []
        for uid in ("nl-mac-disk-headroom", "nl-mac-disk-monitor-missing"):
            for name, expr, expected in preview.disk_cases(rule(uid)):
                self.assertNotIn("node_filesystem_", expr, name)
                tests.append(query_test(expr, [dict(labels="{}", value=expected)]))
        self.run_promtool(tests)

    def test_per_host_labels_and_system_volume_exclusion(self):
        series, samples = [], []
        for host, available in (("healthy", 80e9), ("low", 39e9)):
            for mount in ("/System/Volumes/Data", "/Volumes/ssd", "/Volumes/build-storage",
                          "/System/Volumes/xarts"):
                label = labels(instance=host, job="node", platform="macos", fstype="apfs",
                               mountpoint=mount, device="fixture", device_error="")
                space = available if mount != "/System/Volumes/xarts" else 1e6
                size = 245e9
                if mount == "/Volumes/ssd":
                    size, space = 40e9, (23e9 if host == "healthy" else 5e9)
                elif mount == "/Volumes/build-storage":
                    size = 200e9
                for metric, value in (("avail", space), ("size", size)):
                    series.append(dict(series=f"node_filesystem_{metric}_bytes{label}",
                                       values=str(value)))
                if mount != "/System/Volumes/xarts":
                    # PromQL arithmetic normalizes empty-valued labels away.
                    expected_labels = label.replace('device_error="",', '')
                    samples.append(dict(labels=expected_labels, value=int(host == "low")))
        for host, space, expected in (("quota_gib", 23e9, 0), ("quota_gib_low", 5e9, 1)):
            mount = "/Volumes/ssd"
            label = labels(instance=host, job="node", platform="macos", fstype="apfs",
                           mountpoint=mount, device="fixture", device_error="")
            size = 42949672960
            for metric, value in (("avail", space), ("size", size)):
                series.append(dict(series=f"node_filesystem_{metric}_bytes{label}",
                                   values=str(value)))
            expected_labels = label.replace('device_error="",', '')
            samples.append(dict(labels=expected_labels, value=expected))
        self.run_promtool([query_test(rule("nl-mac-disk-headroom")["data"][0]["model"]["expr"],
                                     samples, series)])

    def test_missing_host_is_not_hidden_by_healthy_host(self):
        series = []
        for host in ("healthy", "missing"):
            label = labels(instance=host, job="node", platform="macos")
            series.append(dict(series="up" + label, values="1"))
        series.append(dict(series="node_filesystem_avail_bytes" + labels(
            instance="healthy", job="node", platform="macos", mountpoint="/System/Volumes/Data"),
            values="80000000000"))
        samples = [dict(labels=labels(instance=host), value=value)
                   for host, value in (("healthy", 0), ("missing", 1))]
        self.run_promtool([query_test(
            rule("nl-mac-disk-monitor-missing")["data"][0]["model"]["expr"], samples, series)])

    def run_promtool(self, tests):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "rules-test.json"
            path.write_text(json.dumps(dict(evaluation_interval="30s", tests=tests)))
            result = subprocess.run([os.environ["PROMTOOL"], "test", "rules", str(path)],
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
