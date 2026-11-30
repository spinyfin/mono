#!/usr/bin/env python3
"""Preview volume rules with Grafana's evaluator, without installing anything.

Usage on the Grafana host with PyYAML:
  python3 preview-volume-alerts.py nativelink-volumes.yaml http://localhost:3000
"""

import copy
import json
import sys
import urllib.request

import yaml


def preview(rule, substitutions, expected, name):
    data = copy.deepcopy(rule["data"])
    expr = data[0]["model"]["expr"]
    for metric, value in substitutions.items():
        expr = expr.replace(metric, value)
    data[0]["model"]["expr"] = expr
    request = urllib.request.Request(
        sys.argv[2] + "/api/v1/eval",
        data=json.dumps(dict(data=data, condition=rule["condition"])).encode(),
        headers={"Content-Type": "application/json"})
    result = json.load(urllib.request.urlopen(request, timeout=30))["results"]["B"]
    assert result["status"] == 200 and not result.get("error"), result
    outputs = [v for frame in result["frames"]
               for column in frame["data"]["values"] for v in column]
    assert outputs and all(v == expected for v in outputs), (name, result)
    print(f"{name}: {'Alerting' if expected else 'Normal'}")


if __name__ == "__main__":
    with open(sys.argv[1]) as source:
        rules = {r["uid"]: r for r in yaml.safe_load(source)["groups"][0]["rules"]}
    stall = rules["nl-mac-volume-stalled"]
    for age, expected in ((10, 0), (60, 0), (61, 1)):
        preview(stall, {"nativelink_volume_seconds_since_success": f"vector({age})"},
                expected, f"response age {age}s")
    monitor = rules["nl-mac-volume-monitor-missing"]
    for name, up, timestamp, expected in (
        ("healthy", "vector(1)", "vector(time())", 0),
        ("scrape failed", "vector(0)", "vector(time())", 1),
        ("probe loop frozen", "vector(1)", "vector(time()-70)", 1),
        ("freshness metric missing", "vector(1)", "volume_preview_missing_metric", 1),
    ):
        preview(monitor, {'up{job="nativelink-volume"}': up,
                         "nativelink_volume_last_check_timestamp_seconds": timestamp},
                expected, name)
