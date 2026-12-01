#!/usr/bin/env python3
"""Preview volume rules with Grafana's evaluator, without installing anything.

Usage on the Grafana host with PyYAML:
  python3 preview-volume-alerts.py nativelink-volumes.yaml http://localhost:3000
"""

import sys

import yaml

import alert_preview


def preview(rule, substitutions, expected, name):
    expr = rule["data"][0]["model"]["expr"]
    for metric, value in substitutions.items():
        expr = expr.replace(metric, value)
    alert_preview.evaluate(sys.argv[2], rule, expr, expected)
    print(f"{name}: {'Alerting' if expected else 'Normal'}")


if __name__ == "__main__":
    with open(sys.argv[1]) as source:
        rules = {r["uid"]: r for r in yaml.safe_load(source)["groups"][0]["rules"]}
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
