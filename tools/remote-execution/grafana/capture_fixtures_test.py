import collections
import io
import re
import unittest

import capture_fixtures

ANCHOR = 1_800_000_000


def dashboard(*targets, variables=()):
    return {
        "time": {"from": "now-1h", "to": "now"},
        "templating": {"list": list(variables)},
        "panels": [{"id": 1, "targets": [{"expr": e, "legendFormat": legend} for e, legend in targets]}],
    }


def samples(board, overrides=None):
    """Map of (metric, labels) to its values in time order."""
    out = io.StringIO()
    capture_fixtures.write_openmetrics(out, board, ANCHOR, overrides)
    series = collections.defaultdict(list)
    for line in out.getvalue().splitlines():
        if line.startswith("#"):
            continue
        head, value, timestamp = line.rsplit(" ", 2)
        name, _, labels = head.partition("{")
        series[name, tuple(sorted(re.findall(r'(\w+)="([^"]*)"', labels)))].append((int(timestamp), float(value)))
    return series


def labels_of(series, metric):
    return [dict(labels) for name, labels in series if name == metric]


class FixtureTest(unittest.TestCase):
    def test_series_satisfy_matchers_grouping_and_legends(self):
        series = samples(
            dashboard(
                ('sum by (kind) (rate(calls_total{method="Get",code=~"0|5"}[5m]))', "{{region}}"),
            )
        )
        found = labels_of(series, "calls_total")
        self.assertEqual({row["method"] for row in found}, {"Get"})
        self.assertEqual({row["code"] for row in found}, {"0", "5"})
        for label in ("kind", "region"):
            self.assertGreater(len({row[label] for row in found}), 1)

    def test_label_replace_reads_the_source_and_does_not_invent_the_result(self):
        series = samples(dashboard(('sum by (machine) (label_replace(done_total, "machine", "$1", "execution_worker_id", "^([a-z]+)-.*"))', "")))
        found = labels_of(series, "done_total")
        self.assertTrue(found)
        for row in found:
            self.assertNotIn("machine", row)
            self.assertRegex(row["execution_worker_id"], "^[a-z]+-")

    def test_label_replace_with_a_matcher_and_an_empty_source_adds_no_labels(self):
        series = samples(dashboard(('label_replace(depth{stage="queued"}, "tier", "all", "", "")', "")))
        self.assertEqual(labels_of(series, "depth"), [{"stage": "queued"}])

    def test_a_created_label_still_reaches_metrics_outside_the_label_replace(self):
        series = samples(dashboard(('sum by (tier) (depth) or label_replace(total_depth, "tier", "all", "", "")', "")))
        self.assertGreater(len({row["tier"] for row in labels_of(series, "depth")}), 1)
        self.assertEqual(labels_of(series, "total_depth"), [{}])

    def test_machine_labels_agree_across_metrics(self):
        series = samples(dashboard(('a_total{job="node"} + on(instance, platform) b_total', "")))
        platforms = {(row["instance"], row["platform"]) for row in labels_of(series, "a_total")}
        self.assertEqual(platforms, {(row["instance"], row["platform"]) for row in labels_of(series, "b_total")})
        self.assertEqual(len(platforms), len({instance for instance, _ in platforms}))

    def test_templated_metric_names_cover_every_option(self):
        custom = {"name": "by", "type": "custom", "query": "action,target"}
        series = samples(dashboard(("rate(load_${by}_total[$__rate_interval])", ""), variables=[custom]))
        self.assertEqual({name for name, _ in series}, {"load_action_total", "load_target_total"})

    def test_history_reaches_back_past_the_longest_lookback(self):
        series = samples(dashboard(("increase(a_total[24h])", "")))
        ((first, _), *_, (last, _)) = next(iter(series.values()))
        self.assertLessEqual(first, ANCHOR - 25 * 3600)
        self.assertEqual(last, ANCHOR)

    def test_histograms_are_cumulative_over_time_and_buckets(self):
        series = samples(dashboard(("histogram_quantile(0.9, sum by (le) (rate(wait_seconds_bucket[5m])))", "")))
        by_bound = {float(dict(labels)["le"]): values for (_, labels), values in series.items()}
        counts = [[v for _, v in by_bound[bound]] for bound in sorted(by_bound)]
        for column in counts:
            self.assertEqual(column, sorted(column))
        for narrower, wider in zip(counts, counts[1:]):
            self.assertTrue(all(a <= b for a, b in zip(narrower, wider)))
        self.assertGreater(counts[-1][-1], counts[-1][0])

    def test_output_size_buckets_answer_exact_bound_matchers(self):
        series = samples(
            dashboard(
                ('increase(x_output_size_bytes_bucket{le="1.048576e+06"}[1h]) + increase(x_output_size_bytes_bucket{le="+Inf"}[1h])', ""),
            )
        )
        last = {dict(labels)["le"]: values[-1][1] for (_, labels), values in series.items()}
        # Both ends of a size class exist, and there are results on each side of 1 MiB.
        self.assertGreater(last["1.048576e+06"], 0)
        self.assertGreater(last["+Inf"], last["1.048576e+06"])

    def test_blob_read_misses_are_rare(self):
        series = samples(dashboard(('sum by (cache_type) (rate(reads_total{lookup="read",result=~"hit|miss",cache_type=~"cas_small|cas_large"}[5m]))', "")))
        totals = collections.Counter()
        for (_, labels), values in series.items():
            # The fixtures also cover `ac`, which the query leaves out and which does miss.
            if dict(labels)["cache_type"] != "ac":
                totals[dict(labels)["result"]] += values[-1][1] - values[0][1]
        self.assertGreater(totals["miss"], 0)
        self.assertLess(totals["miss"], 0.02 * totals["hit"])

    def test_output_is_repeatable(self):
        board = dashboard(("rate(a_total[5m]) / b_bytes", ""))
        self.assertEqual(samples(board), samples(board))

    def test_overrides_set_labels_and_values(self):
        series = samples(
            dashboard(("sum by (tier) (queue_depth)", "")),
            {"metrics": {"queue_depth": {"labels": {"tier": ["gold"]}, "value": 7}}},
        )
        self.assertEqual(list(series), [("queue_depth", (("tier", "gold"),))])
        self.assertEqual({v for _, v in series["queue_depth", (("tier", "gold"),)]}, {7.0})

    def test_overrides_reach_machine_labels(self):
        board = dashboard(("sum by (instance, platform, execution_worker_id) (busy)", ""))
        rows = labels_of(samples(board, {"labels": {"platform": ["linux"]}}), "busy")
        self.assertEqual({row["platform"] for row in rows}, {"linux"})
        self.assertGreater(len({row["instance"] for row in rows}), 1)

        rows = labels_of(samples(board, {"labels": {"instance": ["box"], "execution_worker_id": ["w1", "w2"]}}), "busy")
        self.assertEqual({row["instance"] for row in rows}, {"box"})
        self.assertEqual({row["execution_worker_id"] for row in rows}, {"w1", "w2"})

    def test_history_exceeding_72h_keeps_dense_recent_samples(self):
        board = dashboard(("increase(a_total[$__range])", ""))
        board["time"] = {"from": "now-72h", "to": "now"}
        history = capture_fixtures.history_seconds(board)
        self.assertGreater(history, 72 * 3600)
        offsets = capture_fixtures.sample_offsets(history, capture_fixtures.dashboard_range(board))
        recent = [o for o in offsets if o >= -72 * 3600]
        self.assertTrue(recent)
        self.assertLessEqual(recent[0], -72 * 3600 + 120)
        gaps = [b - a for a, b in zip(recent, recent[1:])]
        self.assertTrue(gaps)
        self.assertLessEqual(max(gaps), 120)
        self.assertEqual(recent[-1], 0)

    def test_year_range_uses_sparse_offsets_and_made_up_repo_totals(self):
        board = dashboard(("sum(repo_code_lines{repo=~\".*\"})", ""))
        board["time"] = {"from": "now-1y", "to": "now"}
        series = samples(board)
        values = next(iter(series.values()))
        self.assertLess(len(values), 5000)
        self.assertGreater(len(values), 300)
        first, last = values[0][0], values[-1][0]
        self.assertLessEqual(first, ANCHOR - 360 * 86400)
        self.assertEqual(last, ANCHOR)
        by_repo = {
            dict(labels)["repo"]: [v for _, v in points]
            for (name, labels), points in series.items()
            if name == "repo_code_lines"
        }
        self.assertEqual(set(by_repo), {"appoint", "flunge", "mono"})
        self.assertLess(by_repo["appoint"][-1], by_repo["flunge"][-1])
        self.assertLess(by_repo["flunge"][-1], by_repo["mono"][-1])
        self.assertGreater(by_repo["mono"][-1], by_repo["mono"][0])

    def test_per_metric_machine_override_beats_the_global_one(self):
        board = dashboard(("sum by (host, os) (busy)", ""))
        overrides = {"labels": {"host": ["a"]}, "metrics": {"busy": {"labels": {"host": ["b"], "os": ["linux"]}}}}
        self.assertEqual(labels_of(samples(board, overrides), "busy"), [{"host": "b", "os": "linux"}])


if __name__ == "__main__":
    unittest.main()
