#!/usr/bin/env python3
"""Preview volume rules with Grafana's evaluator, without installing anything.

Usage on the Grafana host with PyYAML:
  python3 preview-volume-alerts.py nativelink-volumes.yaml http://localhost:3000
"""

import sys
import re

import alert_preview


def preview(rule, substitutions, expected, name):
    expr = rule["data"][0]["model"]["expr"]
    for metric, value in substitutions.items():
        expr = expr.replace(metric, value)
    alert_preview.evaluate(sys.argv[2], rule, expr, expected)
    print(f"{name}: {'Alerting' if expected else 'Normal'}")


def disk_cases(rule):
    """Exercise both limits, equality, and unavailable per-host metrics."""
    if rule["uid"] == "nl-mac-disk-headroom":
        samples = (
            ("healthy", 80e9, 245e9, 0),
            ("absolute boundary", 40e9, 245e9, 0),
            ("absolute low", 39e9, 245e9, 1),
            ("ratio boundary", 75e9, 500e9, 0),
            ("ratio low", 74e9, 500e9, 1),
            ("healthy 40 GB quota", 23e9, 40e9, 0),
            ("quota ratio boundary", 6e9, 40e9, 0),
            ("quota exhausted", 5e9, 40e9, 1),
            ("healthy 40 GiB quota", 23e9, 42949672960, 0),
            ("40 GiB quota ratio boundary", 6442450944, 42949672960, 0),
            ("40 GiB quota exhausted", 5e9, 42949672960, 1),
            ("just above 40e9 still percent-only", 23e9, 41e9, 0),
            ("exhausted", 0, 245e9, 1),
        )
        cases = [(name, {"node_filesystem_avail_bytes": f"vector({avail})",
                         "node_filesystem_size_bytes": f"vector({size})"}, expected)
                 for name, avail, size, expected in samples]
    else:
        cases = [
            ("healthy monitor", {"up": "vector(1)",
                                 "node_filesystem_avail_bytes": "vector(80e9)"}, 0),
            ("scrape failed", {"up": "vector(0)",
                               "node_filesystem_avail_bytes": "disk_preview_absent"}, 1),
            ("filesystem missing", {"up": "vector(1)",
                                    "node_filesystem_avail_bytes": "disk_preview_absent"}, 1),
        ]
    for name, values, expected in cases:
        expr = rule["data"][0]["model"]["expr"]
        for metric, value in values.items():
            expr = re.sub(r"\b" + metric + r"\{[^}]*\}", value, expr)
        yield name, expr, expected


if __name__ == "__main__":
    import yaml

    with open(sys.argv[1]) as source:
        rules = {r["uid"]: r for r in yaml.safe_load(source)["groups"][0]["rules"]}
    for uid in ("nl-mac-disk-headroom", "nl-mac-disk-monitor-missing"):
        rule = rules[uid]
        for name, expr, expected in disk_cases(rule):
            alert_preview.evaluate(sys.argv[2], rule, expr, expected)
            print(f"{name}: {'Alerting' if expected else 'Normal'}")
    stall = rules["nl-mac-volume-stalled"]
    for age, expected in ((10, 0), (60, 0), (61, 1)):
        preview(stall, {"nativelink_volume_seconds_since_response": f"vector({age})"},
                expected, f"response age {age}s")
    persistent = rules["nl-mac-volume-persistent-error"]
    for name, age, error, expected in (
        ("quick failure, recent success", 100, 1, 0),
        ("quick failure for over 15 minutes", 901, 1, 1),
        ("old success age but no error", 901, 0, 0),
    ):
        preview(persistent, {"nativelink_volume_seconds_since_success": f"vector({age})",
                             "nativelink_volume_probe_error": f"vector({error})"},
                expected, name)
    monitor = rules["nl-mac-volume-monitor-missing"]
    for name, up, timestamp, expected in (
        ("healthy", "vector(1)", "vector(time())", 0),
        ("scrape failed", "vector(0)", "volume_preview_missing_metric", 1),
        ("probe loop frozen", "vector(1)", "vector(time()-70)", 1),
        ("freshness metric missing", "vector(1)", "volume_preview_missing_metric", 1),
    ):
        preview(monitor, {'up{job="nativelink-volume"}': up,
                         "nativelink_volume_last_check_timestamp_seconds": timestamp},
                expected, name)
