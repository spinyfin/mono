"""Evaluates the overview dashboard's output-size panel queries with promtool."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

DASHBOARD = Path(__file__).resolve().parent / "dashboards" / "nativelink-overview.json"
HIT = "nativelink_action_cache_hit_output_size_bytes_bucket"
RUN = "nativelink_execution_output_size_bytes_bucket"
BOUNDS = ("1024", "1.048576e+06", "1.048576e+07", "1.048576e+08", "1.073741824e+09", "+Inf")
# The first bound that holds a result of each size class.
CLASS_BOUND = {"0 to 1 MiB": "1024", "1 to 10 MiB": "1.048576e+07", "10 to 100 MiB": "1.048576e+08", "> 100 MiB": "1.073741824e+09"}


def histogram(metric, per_minute, labels=""):
    """Cumulative bucket series growing by `per_minute` results of each class."""
    series, running = [], 0
    for bound in BOUNDS:
        running += sum(n for name, n in per_minute.items() if CLASS_BOUND[name] == bound)
        series.append({"series": f'{metric}{{le="{bound}"{labels}}}', "values": f"0+{running}x120"})
    return series


def panel_expr(title):
    panels = json.loads(DASHBOARD.read_text())["panels"]
    (panel,) = [p for p in panels if p.get("title") == title]
    (target,) = panel["targets"]
    return target["expr"]


def evaluate(input_series, expected):
    """Assert each panel's value per size class after two hours of `input_series`."""
    checks = [
        {
            "expr": panel_expr(title),
            "eval_time": "2h",
            "exp_samples": [{"labels": f'{{size="{size}"}}', "value": value} for size, value in values.items()],
        }
        for title, values in expected.items()
    ]
    # Extrapolation leaves float noise, hence the fuzzy comparison.
    case = {"fuzzy_compare": True, "tests": [{"interval": "1m", "input_series": input_series, "promql_expr_test": checks}]}
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "test.yml"
        path.write_text(json.dumps(case))
        result = subprocess.run([os.environ["PROMTOOL"], "test", "rules", str(path)], capture_output=True, text=True)
    if result.returncode:
        raise AssertionError(result.stdout + result.stderr)


RATE = "Action-cache hit rate by output size"
VOLUME = "Action-cache lookups behind each hit rate"


class OutputSizePanelsTest(unittest.TestCase):
    def test_each_size_class_divides_its_hits_by_hits_plus_executions(self):
        hits = {"0 to 1 MiB": 3, "1 to 10 MiB": 1, "10 to 100 MiB": 2, "> 100 MiB": 1}
        # Two workers' executions add up within a class.
        series = (
            histogram(HIT, hits)
            + histogram(RUN, {"0 to 1 MiB": 1, "1 to 10 MiB": 1, "10 to 100 MiB": 1, "> 100 MiB": 3}, ',execution_worker_id="a"')
            + histogram(RUN, {"0 to 1 MiB": 0, "1 to 10 MiB": 2, "10 to 100 MiB": 1, "> 100 MiB": 1}, ',execution_worker_id="b"')
        )
        evaluate(
            series,
            {
                RATE: {"0 to 1 MiB": 75, "1 to 10 MiB": 25, "10 to 100 MiB": 50, "> 100 MiB": 20},
                VOLUME: {"0 to 1 MiB": 240, "1 to 10 MiB": 240, "10 to 100 MiB": 240, "> 100 MiB": 300},
            },
        )

    def test_without_the_hit_metric_there_is_no_data_rather_than_zero(self):
        executions = {"0 to 1 MiB": 1, "1 to 10 MiB": 1, "10 to 100 MiB": 1, "> 100 MiB": 1}
        evaluate(histogram(RUN, executions), {RATE: {}, VOLUME: {}})


if __name__ == "__main__":
    unittest.main()
