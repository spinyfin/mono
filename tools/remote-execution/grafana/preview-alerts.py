#!/usr/bin/env python3
"""Preview provisioned alert thresholds with synthetic inputs; never installs rules.

Run on the Grafana host with PyYAML available:
  python3 preview-alerts.py nativelink-hub.yaml http://localhost:3000

The PromQL operators and Grafana threshold models come from the provisioning
file. Only source series are replaced, so no production thresholds are changed.
Preview evaluates the firing condition; it does not wait out the rule's `for`.
"""
import re
import sys

import yaml

import alert_preview

rules = yaml.safe_load(open(sys.argv[1]))["groups"][0]["rules"]
values = {
    "nativelink_hub_store_health_timeouts_total": 4,
    "nativelink_hub_status_up": 0,
    "nativelink_hub_start_time_seconds": "time() - 600",
    "nativelink_hub_start_time_seconds_changes": 3,
    "nativelink_hub_expected_workers": 10,
    "nativelink_hub_connected_workers": 8,
    "nativelink_hub_unexpected_workers": 0,
    "nativelink_pool_admin_up": 1,
    "nativelink_hub_command_timeouts_total": 18,
    "nativelink_hub_action_kills_total": 24,
    "nativelink_hub_worker_kill_ack_evictions_total": 1,
    "nativelink_hub_scheduler_action_timeouts_total": 4,
    "nativelink_hub_compressed_upload_decoded_size_errors_total": 7,
    "nativelink_hub_store_enospc_errors_total": 120,
    "nativelink_hub_ext4_dir_index_full_total": 140,
    "nativelink_hub_cache_used_bytes": 97,
    "nativelink_hub_cache_filesystem_bytes": 100,
    "nativelink_hub_journal_watch_up": 0,
    "nativelink_hub_kernel_journal_watch_up": 0,
    "nativelink_hub_status_last_probe_timestamp_seconds": "time() - 120",
    "node_textfile_mtime_seconds": "time()",
    "nativelink_hub_version_behind_approved_since_timestamp_seconds": "time() - 25200",
    "nativelink_hub_version_behind_built_since_timestamp_seconds": "time() - 25200",
    "buildkite_jobs_finished_total": 1,
}
_TEXTFILE_MTIME = 'node_textfile_mtime_seconds{file=~".*nativelink_hub.prom"}'


def preview(rule, inputs, scrape_up=0, expected=1, omit=()):
    expr = rule["data"][0]["model"]["expr"]
    # A synthetic linear counter exercises increase() over the original window.
    def _synthetic_increase(match):
        metric, count, unit = match[1], int(match[2]), match[3]
        seconds = count * (3600 if unit == "h" else 60)
        step = "5m" if unit == "h" else "15s"
        return f"increase((vector(time() * {inputs[metric]} / {seconds}))[{count}{unit}:{step}])"

    expr = re.sub(r"increase\((\w+)(?:\{[^}]*\})?\[(\d+)([mh])\]\)", _synthetic_increase, expr)
    # changes() of a start-time gauge cannot be synthesized as a stepping
    # series through vector(); inject the count the rule is meant to see.
    expr = re.sub(
        r"changes\((\w+)\[(\d+)m\]\)",
        lambda m: f"vector({inputs[m[1] + '_changes']})",
        expr,
    )
    if "node_textfile_mtime_seconds" in omit:
        expr = expr.replace(_TEXTFILE_MTIME, "nativelink_hub_textfile_mtime_missing_preview")
    else:
        expr = expr.replace(_TEXTFILE_MTIME, f"vector({inputs['node_textfile_mtime_seconds']})")
    expr = expr.replace('up{job="nativelink-pool"}', f'vector({scrape_up})')
    for name, value in inputs.items():
        if name in omit or name == "node_textfile_mtime_seconds" or name.endswith("_changes"):
            continue
        expr = re.sub(rf"\b{name}\b", f"vector({value})", expr)
    for name in omit:
        if name == "node_textfile_mtime_seconds":
            continue
        expr = re.sub(rf"\b{name}\b", f"{name}_missing_preview", expr)
    alert_preview.evaluate(sys.argv[2], rule, expr, expected)
    state = "Alerting" if expected else "Normal"
    print(f"{rule['uid']}: {state} threshold={expected}; synthetic query: {expr}")


for rule in rules:
    preview(rule, values)
    if rule["uid"] == "nl-hub-workers-below-normal":
        preview(
            rule,
            dict(
                values,
                nativelink_hub_expected_workers=13,
                nativelink_hub_connected_workers=13,
                nativelink_hub_unexpected_workers=0,
            ),
            expected=0,
        )
        preview(
            rule,
            dict(
                values,
                nativelink_hub_expected_workers=13,
                nativelink_hub_connected_workers=13,
                nativelink_hub_unexpected_workers=1,
            ),
            expected=1,
        )
        preview(
            rule,
            dict(
                values,
                nativelink_hub_expected_workers=13,
                nativelink_hub_connected_workers=13,
            ),
            omit=("nativelink_hub_unexpected_workers",),
            expected=0,
        )
        preview(
            rule,
            dict(
                values,
                nativelink_hub_expected_workers=13,
                nativelink_hub_connected_workers=12,
            ),
            omit=("nativelink_hub_unexpected_workers",),
            expected=1,
        )
    if rule["uid"] == "nl-hub-kills-timeouts-burst":
        preview(rule, dict(values, nativelink_hub_command_timeouts_total=0))
        preview(rule, dict(values, nativelink_hub_action_kills_total=0))
    if rule["uid"] in ("nl-hub-store-enospc", "nl-hub-ext4-dir-index-full"):
        preview(rule, dict(values, nativelink_hub_store_enospc_errors_total=0,
                           nativelink_hub_ext4_dir_index_full_total=0), expected=0)
    if rule["uid"] == "nl-hub-restart-loop":
        preview(rule, dict(values, nativelink_hub_start_time_seconds_changes=1), expected=0)
        preview(rule, dict(values, nativelink_hub_start_time_seconds_changes=2), expected=0)
    if rule["uid"] == "nl-hub-monitoring-unavailable":
        healthy = dict(values, nativelink_hub_journal_watch_up=1,
                       nativelink_hub_kernel_journal_watch_up=1,
                       nativelink_hub_status_last_probe_timestamp_seconds="time()")
        preview(rule, healthy, scrape_up=1, expected=0)
        preview(rule, healthy, scrape_up=0)
        preview(rule, dict(healthy, nativelink_hub_journal_watch_up=0), scrape_up=1)
        preview(rule, dict(healthy, nativelink_hub_kernel_journal_watch_up=0), scrape_up=1)
        # NL_HEALTH_KERNEL_JOURNAL_WATCH=0 exports no kernel series: not an outage.
        preview(rule, healthy, scrape_up=1, omit=("nativelink_hub_kernel_journal_watch_up",), expected=0)
        preview(rule, dict(healthy, nativelink_hub_status_last_probe_timestamp_seconds="time() - 120"), scrape_up=1)
        preview(rule, healthy, scrape_up=1, omit=("nativelink_hub_start_time_seconds",))
        preview(rule, healthy, scrape_up=1, omit=("nativelink_hub_expected_workers",))
        preview(rule, dict(healthy, node_textfile_mtime_seconds="time() - 180"), scrape_up=1)
    if rule["uid"] == "nl-hub-version-drift":
        preview(
            rule,
            dict(
                values,
                nativelink_hub_version_behind_approved_since_timestamp_seconds=0,
                nativelink_hub_version_behind_built_since_timestamp_seconds=0,
            ),
            expected=0,
        )
        preview(
            rule,
            dict(
                values,
                nativelink_hub_version_behind_approved_since_timestamp_seconds="time() - 3600",
                nativelink_hub_version_behind_built_since_timestamp_seconds="time() - 3600",
            ),
            expected=0,
        )
        preview(
            rule,
            dict(
                values,
                nativelink_hub_version_behind_approved_since_timestamp_seconds=0,
                nativelink_hub_version_behind_built_since_timestamp_seconds="time() - 90000",
            ),
            expected=1,
        )
        preview(
            rule,
            dict(
                values,
                nativelink_hub_version_behind_built_since_timestamp_seconds="time() - 90000",
            ),
            omit=("nativelink_hub_version_behind_approved_since_timestamp_seconds",),
            expected=1,
        )
    if rule["uid"] == "nl-worker-rollout-failed":
        preview(rule, dict(values, buildkite_jobs_finished_total=0), expected=0)
