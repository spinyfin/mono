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


def rule(uid, filename="nativelink-volumes.yaml"):
    text = (GRAFANA / "alerting" / filename).read_text()
    block = text.split(f"      - uid: {uid}\n", 1)[1].split("      - uid:", 1)[0]
    # Read the committed folded PromQL block rather than a parallel copy of it.
    match = re.search(
        r"              expr: >-\n((?:                [^\n]+\n)+)",
        block,
    )
    assert match is not None, f"missing folded expr in {uid}"
    expr = " ".join(line.strip() for line in match[1].splitlines())
    threshold = re.search(r"evaluator:\n\s+params:\n\s+- ([0-9.]+)\n\s+type: (\w+)", block)
    return dict(
        uid=uid,
        threshold=float(threshold[1]) if threshold else None,
        threshold_type=threshold[2] if threshold else None,
        data=[dict(model=dict(expr=expr))],
    )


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

    def test_counts_include_below_cutoff_counterpart_for_correct_hit_share(self):
        tests = []
        for projection in ("action", "package", "target", "source"):
            metric = f"nativelink_workload_{projection}_actions_total"
            traffic = (("compile", "executed", 20), ("compile", "cache_hit", 2),
                       ("test", "executed", 1), ("test", "cache_hit", 30),
                       ("idle", "executed", 0), ("small", "executed", 0.5))
            series = [dict(series=metric + labels(platform="linux", group=group, outcome=outcome),
                           values=f"0+{increment}x10") for group, outcome, increment in traffic]
            expected = [dict(labels=labels(platform="linux", group=group, outcome=outcome,
                                          Workload="linux " + group), value=value)
                        for group, outcome, value in (("compile", "executed", 200),
                                                     ("compile", "cache_hit", 20),
                                                     ("test", "executed", 10),
                                                     ("test", "cache_hit", 300),
                                                     ("compile", "Hit %", 20 / 220),
                                                     ("test", "Hit %", 300 / 310))]
            series.append(dict(series=metric + labels(platform="macos", group="cached", outcome="cache_hit"),
                               values="0+5x10"))
            expected.extend(dict(labels=labels(platform="macos", group="cached", outcome=outcome,
                                              Workload="macos cached"), value=value)
                            for outcome, value in (("executed", 0), ("cache_hit", 50), ("Hit %", 1)))
            tests.append(dict(interval="1m", input_series=series, promql_expr_test=[dict(
                expr=self.workload_expression("nativelink-workers.json", 71, projection=projection),
                eval_time="10m", exp_samples=expected)]))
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

    def test_series_first_appearing_inside_the_window_counts_its_first_value(self):
        born = "_x5 50x5"  # first sample at 6m, already holding its value
        tests = []
        for panel, ref, metric, extra, expected in (
                (70, "A", "slot_seconds_total", {}, 50),
                (71, "A", "actions_total", {"outcome": "executed"}, 50),
                (73, "A", "slot_seconds_total", {}, 50 / 600)):
            series = labels(platform="linux", group="rare", **extra)
            result = dict(platform="linux", group="rare", **(dict(extra, Workload="linux rare") if panel == 71 else {}))
            samples = [dict(labels=labels(**result), value=expected)]
            if panel == 71:
                samples.extend(dict(labels=labels(platform="linux", group="rare", outcome=outcome,
                                                 Workload="linux rare"), value=0)
                               for outcome in ("cache_hit", "Hit %"))
            if panel == 70:
                samples.append(dict(labels=labels(platform="linux", group="other"), value=0))
            tests.append(dict(
                interval="1m",
                input_series=[dict(series=f"nativelink_workload_target_{metric}" + series, values=born)],
                promql_expr_test=[dict(expr=self.workload_expression("nativelink-workers.json", panel, ref),
                                       eval_time="10m", exp_samples=samples)]))
        buckets = [dict(series="nativelink_workload_target_duration_seconds_bucket"
                        + labels(platform="linux", group="rare", le=le), values=values)
                   for le, values in (("60", "_x5 0x5"), ("120", "_x5 2x5"), ("+Inf", "_x5 2x5"))]
        slot = dict(series="nativelink_workload_target_slot_seconds_total"
                    + labels(platform="linux", group="rare"), values=born)
        tests.append(dict(interval="1m", input_series=buckets + [slot], promql_expr_test=[dict(
            expr=self.workload_expression("nativelink-workers.json", 72, "A"), eval_time="10m",
            exp_samples=[dict(labels=labels(platform="linux", group="rare"), value=90)])]))
        self.run_promtool(tests)

    def test_scrape_gap_at_the_window_start_does_not_count_old_totals_again(self):
        # Present before the window, absent at its start (10m), then back.
        series = dict(series="nativelink_workload_target_slot_seconds_total"
                      + labels(platform="linux", group="steady"), values="1000x3 _x8 1000x10")
        self.run_promtool([dict(interval="1m", input_series=[series], promql_expr_test=[dict(
            expr=self.workload_expression("nativelink-workers.json", 70), eval_time="20m",
            exp_samples=[dict(labels=labels(platform="linux", group="other"), value=0)])])])

    def test_queue_and_completion_panels_fall_back_until_the_hub_is_upgraded(self):
        overview, workers = "nativelink-overview.json", "nativelink-workers.json"
        stage = "nativelink_execution_stage_transitions_total" + labels(
            execution_stage="completed", execution_worker_id="linux-1")
        old = [(stage, "0+30x20"),
               ('nativelink_execution_active_count{execution_stage="queued"}', "7x20"),
               ("nativelink_scheduler_queue_depth", "7x20"),
               ("nativelink_scheduler_queue_oldest_age_seconds", "9x20"),
               ("nativelink_execution_queue_time_seconds_sum", "0+15x20"),
               ("nativelink_execution_queue_time_seconds_count", "0+3x20"),
               ('nativelink_execution_queue_time_seconds_bucket{le="10"}', "0+3x20"),
               ('nativelink_execution_queue_time_seconds_bucket{le="+Inf"}', "0+3x20"),
               ('up{instance="linux",job="node",platform="linux"}', "1x20")]
        linux = labels(platform="linux")
        new = old + [("nativelink_execution_completed_count_total" + linux, "0+60x20"),
                     ("nativelink_workload_queue_depth" + linux, "4x20"),
                     ("nativelink_workload_queue_oldest_age_seconds" + linux, "3x20")]
        everything = labels(platform="all")
        # (dashboard, panel, ref, old-hub labels and value, upgraded labels and value)
        cases = (
            (overview, 2, "A", "{}", 60, "{}", 120),
            (overview, 4, "A", everything, 7, linux, 4),
            (overview, 6, "A", linux, 60, linux, 120),
            (overview, 8, "A", "{}", 600, "{}", 1200),
            (overview, 13, "A", "{}", 300, "{}", 600),
            (overview, 123, "D", everything, 5, None, None),
            (overview, 123, "E", everything, 9, linux, 3),
            (overview, 153, "A", everything, 7, linux, 2),
            (workers, 23, "A", everything, 7, linux, 4),
            (workers, 25, "A", everything, 9, linux, 3),
            (workers, 28, "A", everything, 7, linux, 4),
            (workers, 29, "A", everything, 9, linux, 3),
        )
        tests = []
        for series, upgraded in ((old, False), (new, True)):
            checks = []
            for dashboard, panel, ref, old_labels, old_value, new_labels, new_value in cases:
                result, value = (new_labels, new_value) if upgraded else (old_labels, old_value)
                expr = self.workload_expression(dashboard, panel, ref)
                if result is not None and panel in (23, 25, 28, 29):
                    expr = f"max by (platform) ({expr})"  # drop target labels
                checks.append(dict(expr=f"round({expr}, 0.001)", eval_time="10m",
                                   exp_samples=[] if result is None else [dict(labels=result, value=value)]))
            tests.append(dict(interval="30s", promql_expr_test=checks,
                              input_series=[dict(series=name, values=values) for name, values in series]))
        self.run_promtool(tests)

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

    def test_hub_workers_alert_and_overview_ratio_isolate_spot_churn_via_promtool(self):
        remote_exec = Path(__file__).resolve().parents[1]
        exporter_path = remote_exec / "nativelink/worker-slots-exporter.py"
        exp_spec = importlib.util.spec_from_file_location("worker_slots_exporter", exporter_path)
        exporter = importlib.util.module_from_spec(exp_spec)
        exp_spec.loader.exec_module(exporter)

        fleet = json.loads((remote_exec / "nativelink/release/hosts.json").read_text())["hosts"]
        static_names = sorted(h["name"] for h in fleet)
        static_count = len(fleet)

        hub_rule = rule("nl-hub-workers-below-normal", filename="nativelink-hub.yaml")
        self.assertEqual(hub_rule["threshold"], 0.5)
        self.assertEqual(hub_rule["threshold_type"], "gt")
        alert_expr = hub_rule["data"][0]["model"]["expr"]
        ratio_expr = self.workload_expression("nativelink-overview.json", 142, "A")

        def static_row(h, idx, tier=None):
            osf = "macos" if h["platform"].startswith("darwin") else "linux"
            props = {"OSFamily": osf, "cpu_count": str(h["slots"]), "worker-host": h["name"]}
            if tier is not None:
                props["worker_tier"] = tier
            return {
                "id": f"{h['name']}-{idx:08x}-5c8d-6b6c-929e-f6eb2520d280",
                "platform_properties": props,
                "max_inflight_tasks": h["slots"],
                "running_actions": 0,
                "is_paused": False,
                "is_draining": False,
            }

        def spot_row(name, idx, tier="spot"):
            props = {"OSFamily": "linux", "cpu_count": "16", "worker-host": name}
            if tier is not None:
                props["worker_tier"] = tier
            return {
                "id": f"{name}-{idx:08x}-5c8d-6b6c-929e-f6eb2520d280",
                "platform_properties": props,
                "max_inflight_tasks": 16,
                "running_actions": 4,
                "is_paused": False,
                "is_draining": False,
            }

        scrape_labels = labels(job="nativelink-pool", instance="127.0.0.1:9108")

        def parse_scrape_to_series(rendered, start_time_val="0", drop_unexpected=False):
            series = [dict(series="nativelink_hub_start_time_seconds" + scrape_labels, values=start_time_val)]
            for raw in rendered.splitlines():
                line = raw.strip()
                if not line or line.startswith("#"):
                    continue
                metric_part, value_part = line.rsplit(" ", 1)
                if drop_unexpected and metric_part.startswith("nativelink_hub_unexpected_workers"):
                    continue
                if "{" in metric_part:
                    name, rest = metric_part.split("{", 1)
                    labeled = f'{name}{{{rest[:-1]},job="nativelink-pool",instance="127.0.0.1:9108"}}'
                else:
                    labeled = metric_part + scrape_labels
                series.append(dict(series=labeled, values=value_part))
            return series

        full_static = [
            static_row(h, i + 1, tier=("local" if i % 2 == 0 else None))
            for i, h in enumerate(fleet)
        ]
        missing_one_static = [
            w for w in full_static if w["platform_properties"]["worker-host"] != "empiricist"
        ]
        spot1 = spot_row("az-spot-1", 101)
        spot2 = spot_row("az-spot-2", 102)

        saved_env = dict(os.environ)
        try:
            os.environ["NL_HEALTH_EXPECTED_WORKERS"] = str(static_count)
            os.environ["NL_HEALTH_STATIC_WORKERS"] = ",".join(static_names)
            os.environ["NL_HEALTH_EPHEMERAL_WORKERS"] = "az-spot-1,az-spot-2"
            os.environ.pop("NL_HEALTH_EPHEMERAL_WORKERS_ENABLED", None)

            scenarios = [
                # (name, workers, start_time, drop_unexpected, want_alert_val, want_ratio)
                ("static_fleet_alone", full_static, "0", False, 0, 1.0),
                ("static_plus_two_spot", full_static + [spot1, spot2], "0", False, 0, 1.0),
                ("scale_in_to_one_spot", full_static + [spot1], "0", False, 0, 1.0),
                ("scale_in_to_zero_spot", full_static, "0", False, 0, 1.0),
                (
                    "missing_static_masked_by_one_spot",
                    missing_one_static + [spot1],
                    "0",
                    False,
                    1,
                    (static_count - 1) / static_count,
                ),
                (
                    "missing_static_masked_by_two_spot",
                    missing_one_static + [spot1, spot2],
                    "0",
                    False,
                    1,
                    (static_count - 1) / static_count,
                ),
                (
                    "unapproved_spot_prefix",
                    full_static + [spot_row("az-spot-3", 201, tier="spot")],
                    "0",
                    False,
                    1,
                    1.0,
                ),
                (
                    "approved_spot_missing_tier",
                    full_static + [spot_row("az-spot-1", 202, tier=None)],
                    "0",
                    False,
                    1,
                    1.0,
                ),
                (
                    "pre_upgrade_exporter_without_unexpected_metric_ok",
                    full_static,
                    "0",
                    True,
                    0,
                    1.0,
                ),
                (
                    "pre_upgrade_exporter_without_unexpected_metric_missing_one",
                    missing_one_static,
                    "0",
                    True,
                    1,
                    (static_count - 1) / static_count,
                ),
                (
                    "suppressed_during_hub_startup_grace",
                    missing_one_static,
                    "500",
                    False,
                    None,
                    (static_count - 1) / static_count,
                ),
            ]
            prom_tests = []
            for _name, rows, start_val, drop_unexp, want_alert, want_ratio in scenarios:
                rendered = exporter.render_workers(rows)
                series = parse_scrape_to_series(
                    rendered, start_time_val=start_val, drop_unexpected=drop_unexp
                )
                # Evaluate at 10m (time() == 600s > 180s when start_time == 0;
                # time() - 500 == 100s <= 180s during startup grace).
                for s in series:
                    s["values"] = f"{s['values']}x21"
                alert_samples = (
                    [] if want_alert is None else [dict(labels=scrape_labels, value=want_alert)]
                )
                prom_tests.append(
                    dict(
                        interval="30s",
                        input_series=series,
                        promql_expr_test=[
                            dict(expr=alert_expr, eval_time="10m", exp_samples=alert_samples),
                            dict(
                                expr=f"round({ratio_expr}, 0.0001)",
                                eval_time="10m",
                                exp_samples=[dict(labels=scrape_labels, value=round(want_ratio, 4))],
                            ),
                        ],
                    )
                )
            self.run_promtool(prom_tests)
        finally:
            os.environ.clear()
            os.environ.update(saved_env)

    def run_promtool(self, tests):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "rules-test.json"
            path.write_text(json.dumps(dict(evaluation_interval="30s", tests=tests)))
            result = subprocess.run([os.environ["PROMTOOL"], "test", "rules", str(path)],
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
