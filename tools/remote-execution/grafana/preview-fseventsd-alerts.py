#!/usr/bin/env python3
"""Preview the fseventsd alert rules with Grafana's evaluator; installs nothing.

Run on the Grafana host with PyYAML available:
  python3 preview-fseventsd-alerts.py mac-fseventsd.yaml http://localhost:3000

The PromQL operators and the threshold models come from the provisioning
file; only the source series are replaced with synthetic values. Preview
evaluates the firing condition; it does not wait out a rule's `for`.
"""

import re
import sys

import yaml

import alert_preview

GIB = 1 << 30

# (name, footprint bytes, host memory bytes, 1 if the rule should be Alerting)
FOOTPRINT_CASES = (
    ("fresh fseventsd, 5 MB of 16 GB", 5 << 20, 16 * GIB, 0),
    ("largest healthy footprint seen, 233 MB of 16 GB", 233 << 20, 16 * GIB, 0),
    ("exactly an eighth of RAM, 2 GB of 16 GB", 2 * GIB, 16 * GIB, 0),
    ("just over an eighth, 2.1 GB of 16 GB", int(2.1 * GIB), 16 * GIB, 1),
    ("arbitrary on 2026-11-30, 10 GB of 16 GB", 10 * GIB, 16 * GIB, 1),
    ("rascal on 2026-11-30, 19 GB of 16 GB", 19 * GIB, 16 * GIB, 1),
    ("same 2.1 GB on a 64 GB laptop", int(2.1 * GIB), 64 * GIB, 0),
)
# (name, increase of the overflow message count over the hour, 1 if Alerting)
OVERFLOW_CASES = (
    ("no overflow message in the last hour", 0, 0),
    ("one overflow message", 1, 1),
    ("one message, as increase() extrapolates it at a window's edge", 0.97, 1),
)
OVERFLOW_SERIES = 'increase(fseventsd_log_events_total{event="event_table_too_large"}[1h])'
# (name, up, fseventsd_up, footprint collected, last sample timestamp, 1 if Alerting)
MONITOR_CASES = (
    ("healthy", "vector(1)", "vector(1)", "vector(1)", "vector(time())", 0),
    ("scrape failed", "vector(0)", "vector(1)", "vector(1)", "vector(time())", 1),
    ("exporter up but no fseventsd process", "vector(1)", "vector(0)", "vector(0)", "vector(time())", 1),
    ("exporter scrapeable and sampling, but top gave no footprint",
     "vector(1)", "vector(1)", "vector(0)", "vector(time())", 1),
    ("sample 301 s old", "vector(1)", "vector(1)", "vector(1)", "vector(time() - 301)", 1),
    ("sample 240 s old", "vector(1)", "vector(1)", "vector(1)", "vector(time() - 240)", 0),
    ("scrape failed, so the exporter's series are absent",
     "vector(0)", "fseventsd_preview_absent", "fseventsd_preview_absent", "fseventsd_preview_absent", 1),
)


def synthetic(expr, substitutions):
    """`expr` with each source series replaced; longest names first."""
    for series in sorted(substitutions, key=len, reverse=True):
        expr = re.sub(rf"(?<![\w]){re.escape(series)}(?![\w{{])", substitutions[series], expr)
    return expr


def cases(rules):
    """(rule, case name, synthetic expression, expected) for every case."""
    footprint = rules["mac-fseventsd-footprint-high"]
    for name, used, memory, expected in FOOTPRINT_CASES:
        yield footprint, name, synthetic(footprint["data"][0]["model"]["expr"], {
            "fseventsd_phys_footprint_bytes": f"vector({used})",
            "fseventsd_monitor_host_memory_bytes": f"vector({memory})"}), expected
    overflow = rules["mac-fseventsd-event-table-overflow"]
    for name, increase, expected in OVERFLOW_CASES:
        yield overflow, name, synthetic(overflow["data"][0]["model"]["expr"], {
            OVERFLOW_SERIES: f"vector({increase})"}), expected
    monitor = rules["mac-fseventsd-monitor-missing"]
    for name, up, process, footprint, sampled, expected in MONITOR_CASES:
        yield monitor, name, synthetic(monitor["data"][0]["model"]["expr"], {
            'up{job="fseventsd"}': up,
            "fseventsd_up": process,
            "fseventsd_monitor_footprint_up": footprint,
            "fseventsd_monitor_last_sample_timestamp_seconds": sampled}), expected


if __name__ == "__main__":
    with open(sys.argv[1]) as source:
        loaded = {rule["uid"]: rule for rule in yaml.safe_load(source)["groups"][0]["rules"]}
    for rule, name, expr, expected in cases(loaded):
        alert_preview.evaluate(sys.argv[2], rule, expr, expected)
        print(f"{rule['uid']}: {name}: {'Alerting' if expected else 'Normal'}")
