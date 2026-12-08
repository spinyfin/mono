#!/usr/bin/env python3
"""Builds the Buildkite Pipelines dashboard JSON and checks every query against Prometheus.

Usage: make-dashboard.py OUT.json   (run on the Prometheus host)
"""
import json, sys, urllib.parse, urllib.request

DS = {"type": "prometheus", "uid": "PBFA97CFB590B2093"}
ORG_URL = "https://buildkite.com/flunge"
P = 'pipeline=~"$pipeline"'
panels, exprs = [], []
_id = [0]
_y = [0]

STATE_COLORS = {"passed": "green", "failed": "red", "timed_out": "dark-red", "soft_failed": "orange",
                "canceled": "#8e8e8e", "blocked": "yellow", "skipped": "#b8b8b8", "not_run": "#b8b8b8",
                "broken": "#b8b8b8", "expired": "purple"}
STATE_OVERRIDES = [{"matcher": {"id": "byName", "options": s},
                    "properties": [{"id": "color", "value": {"mode": "fixed", "fixedColor": c}}]}
                   for s, c in STATE_COLORS.items()]
RED_AT_ONE = {"mode": "absolute", "steps": [{"color": "green", "value": None}, {"color": "red", "value": 1}]}
WAIT_STEPS = {"mode": "absolute", "steps": [{"color": "green", "value": None}, {"color": "yellow", "value": 120},
                                            {"color": "red", "value": 600}]}
PLAIN = {"mode": "absolute", "steps": [{"color": "blue", "value": None}]}


def nid():
    _id[0] += 1
    return _id[0]


def target(expr, legend="", ref="A", instant=False, table=False, interval=None):
    exprs.append(expr)
    t = {"datasource": DS, "expr": expr, "legendFormat": legend, "refId": ref,
         "instant": instant, "range": not instant}
    if table:
        t["format"] = "table"
    if interval:
        t["interval"] = interval
    return t


def row(title):
    panels.append({"id": nid(), "type": "row", "title": title, "collapsed": False, "panels": [],
                   "gridPos": {"h": 1, "w": 24, "x": 0, "y": _y[0]}})
    _y[0] += 1


def place(items, h):
    """Lays a list of (panel, width) left to right on one line of height h."""
    x = 0
    for p, w in items:
        p["gridPos"] = {"h": h, "w": w, "x": x, "y": _y[0]}
        panels.append(p)
        x += w
    _y[0] += h


def stat(title, expr, desc, unit="short", decimals=0, thresholds=PLAIN, legend="", instant=True, text_mode="auto", graph="none"):
    return {"id": nid(), "title": title, "type": "stat", "datasource": DS, "description": desc,
            "targets": [target(expr, legend, instant=instant)],
            "fieldConfig": {"defaults": {"unit": unit, "decimals": decimals, "thresholds": thresholds,
                                         "color": {"mode": "thresholds"}, "noValue": "–"}, "overrides": []},
            "options": {"reduceOptions": {"calcs": ["lastNotNull"]}, "colorMode": "value", "graphMode": graph,
                        "textMode": text_mode}}


def series(title, targets, desc, unit="short", bars=False, stack=False, overrides=None, maxv=None, decimals=None, thresholds=None):
    custom = {"lineWidth": 2, "fillOpacity": 0, "showPoints": "never", "spanNulls": False}
    if bars:
        custom = {"drawStyle": "bars", "lineWidth": 0, "fillOpacity": 85, "barAlignment": -1,
                  "stacking": {"mode": "normal" if stack else "none"}}
    defaults = {"unit": unit, "min": 0, "custom": custom}
    if maxv is not None:
        defaults["max"] = maxv
    if decimals is not None:
        defaults["decimals"] = decimals
    if thresholds:
        defaults["thresholds"] = thresholds
        custom["thresholdsStyle"] = {"mode": "dashed"}
    return {"id": nid(), "title": title, "type": "timeseries", "datasource": DS, "description": desc,
            "targets": targets, "fieldConfig": {"defaults": defaults, "overrides": overrides or []},
            "options": {"legend": {"displayMode": "table", "placement": "right", "calcs": ["mean", "max"]},
                        "tooltip": {"mode": "multi", "sort": "desc"}}}


def bars(title, expr, legend, desc, unit="short", color="blue", decimals=0):
    return {"id": nid(), "title": title, "type": "bargauge", "datasource": DS, "description": desc,
            "targets": [target(expr, legend, instant=True)],
            "fieldConfig": {"defaults": {"unit": unit, "min": 0, "decimals": decimals, "noValue": "none",
                                         "color": {"mode": "fixed", "fixedColor": color}}, "overrides": []},
            "options": {"reduceOptions": {"calcs": ["lastNotNull"]}, "orientation": "horizontal",
                        "displayMode": "gradient"}}


def state_mapping():
    return [{"type": "value", "options": {s: {"text": s.replace("_", " "), "color": c, "index": i}
                                          for i, (s, c) in enumerate(STATE_COLORS.items())}}]


# ---------------------------------------------------------------- Now
row("Now")
place([
    (stat("Builds running", 'sum(buildkite_builds_active{state=~"running|failing|canceling"}) or vector(0)',
          "Builds that have started and not finished, across every pipeline."), 4),
    (stat("Jobs waiting for an agent", "sum(buildkite_queues_scheduled_jobs_count) or vector(0)",
          "Jobs that are ready to run and have no agent yet, from Buildkite's own collector.",
          thresholds={"mode": "absolute", "steps": [{"color": "green", "value": None}, {"color": "yellow", "value": 5},
                                                    {"color": "red", "value": 20}]}), 4),
    (stat("Longest wait now", "max(buildkite_oldest_waiting_job_age_seconds) or vector(0)",
          "How long the longest-waiting job has been ready to run. Read from the builds API once a minute.",
          unit="s", thresholds=WAIT_STEPS), 4),
    (stat("Agents busy, by queue",
          "buildkite_queues_busy_agent_count and on(queue) (buildkite_queues_total_agent_count > 0)",
          "Agents running a job now, for each queue that has agents.", legend="{{queue}}",
          text_mode="value_and_name"), 4),
    (stat("Agents connected, by queue", "buildkite_queues_total_agent_count > 0",
          "Agents registered with Buildkite, for each queue that has any.", legend="{{queue}}",
          text_mode="value_and_name"), 4),
    (stat("Pipelines failing on main", 'count(buildkite_pipeline_last_build_passed{branch="main"} == 0) or vector(0)',
          "Pipelines whose latest finished build on the default branch failed.", thresholds=RED_AT_ONE), 4),
], 5)

latest = {"id": nid(), "title": "Latest result on main, by pipeline", "type": "table", "datasource": DS,
          "description": "The result of each pipeline's most recent passed or failed build on its default branch, and when it finished. A pipeline appears once it has had a build since the collector was installed or in the day before.",
          "targets": [target('buildkite_pipeline_last_build_passed{branch="main"}', ref="A", instant=True, table=True),
                      target('1000 * buildkite_pipeline_last_build_finished_timestamp_seconds{branch="main"}', ref="B", instant=True, table=True)],
          "transformations": [
              {"id": "merge", "options": {}},
              {"id": "organize", "options": {
                  "excludeByName": {"Time": True, "branch": True, "__name__": True, "instance": True, "job": True},
                  "indexByName": {"pipeline": 0, "Value #A": 1, "Value #B": 2},
                  "renameByName": {"pipeline": "Pipeline", "Value #A": "Latest result", "Value #B": "Finished"}}}],
          "fieldConfig": {"defaults": {"custom": {"align": "left"}}, "overrides": [
              {"matcher": {"id": "byName", "options": "Latest result"}, "properties": [
                  {"id": "mappings", "value": [{"type": "value", "options": {
                      "1": {"text": "passed", "color": "green", "index": 0},
                      "0": {"text": "failed", "color": "red", "index": 1}}}]},
                  {"id": "custom.cellOptions", "value": {"type": "color-text"}}]},
              {"matcher": {"id": "byName", "options": "Finished"}, "properties": [{"id": "unit", "value": "dateTimeFromNow"}]},
              {"matcher": {"id": "byName", "options": "Pipeline"}, "properties": [
                  {"id": "links", "value": [{"title": "Open the pipeline in Buildkite", "targetBlank": True,
                                             "url": ORG_URL + "/${__value.raw}"}]}]}]},
          "options": {"showHeader": True, "sortBy": [{"displayName": "Latest result", "desc": False}]}}

recent = {"id": nid(), "title": "Recent builds", "type": "table", "datasource": DS,
          "description": "The last 40 builds to finish, newest first. Failed steps lists the steps that failed and were not retried. The build number links to the build in Buildkite.",
          "targets": [target('1000 * buildkite_recent_build_finished_timestamp_seconds{%s}' % P, instant=True, table=True)],
          "transformations": [
              {"id": "convertFieldType", "options": {"fields": {}, "conversions": [
                  {"targetField": "duration_s", "destinationType": "number"}]}},
              {"id": "organize", "options": {
                  "excludeByName": {"Time": True, "__name__": True, "instance": True, "job": True, "branch": True, "commit": True},
                  "indexByName": {"Value": 0, "pipeline": 1, "number": 2, "state": 3, "duration_s": 4, "kind": 5,
                                  "source": 6, "failed_steps": 7, "message": 8},
                  "renameByName": {"Value": "Finished", "pipeline": "Pipeline", "number": "Build", "state": "Result",
                                   "duration_s": "Took", "kind": "Branch kind", "source": "Started by",
                                   "failed_steps": "Failed steps", "message": "Message"}}}],
          "fieldConfig": {"defaults": {"custom": {"align": "left"}}, "overrides": [
              {"matcher": {"id": "byName", "options": "Finished"}, "properties": [
                  {"id": "unit", "value": "dateTimeFromNow"}, {"id": "custom.width", "value": 140}]},
              {"matcher": {"id": "byName", "options": "Took"}, "properties": [
                  {"id": "unit", "value": "s"}, {"id": "custom.width", "value": 90}]},
              {"matcher": {"id": "byName", "options": "Result"}, "properties": [
                  {"id": "mappings", "value": state_mapping()},
                  {"id": "custom.cellOptions", "value": {"type": "color-text"}}, {"id": "custom.width", "value": 90}]},
              {"matcher": {"id": "byName", "options": "Build"}, "properties": [
                  {"id": "custom.width", "value": 80},
                  {"id": "links", "value": [{"title": "Open the build in Buildkite", "targetBlank": True,
                                             "url": ORG_URL + "/${__data.fields.Pipeline}/builds/${__value.raw}"}]}]},
              {"matcher": {"id": "byName", "options": "Branch kind"}, "properties": [{"id": "custom.width", "value": 110}]},
              {"matcher": {"id": "byName", "options": "Started by"}, "properties": [{"id": "custom.width", "value": 100}]}]},
          "options": {"showHeader": True, "sortBy": [{"displayName": "Finished", "desc": True}]}}
place([(latest, 8), (recent, 16)], 10)

# ---------------------------------------------------------------- Builds
row("Builds (selected pipelines, over the dashboard's time range)")
fin = 'buildkite_builds_finished_total{%s%%s}' % P
dur = 'buildkite_build_duration_seconds_bucket{%s,state="passed"}' % P
place([
    (stat("Builds finished", 'sum(increase(%s[$__range])) or vector(0)' % (fin % ""),
          "Builds that finished in the time range, whatever the result."), 4),
    (stat("Pass rate", '100 * sum(increase(%s[$__range])) / sum(increase(%s[$__range]))' % (fin % ',state="passed"', fin % ',state=~"passed|failed"'),
          "Passed builds as a share of passed and failed builds. Canceled and skipped builds are left out.",
          unit="percent", decimals=1,
          thresholds={"mode": "absolute", "steps": [{"color": "red", "value": None}, {"color": "yellow", "value": 80},
                                                    {"color": "green", "value": 95}]}), 4),
    (stat("Failed builds", 'sum(increase(%s[$__range])) or vector(0)' % (fin % ',state="failed"'),
          "Builds that finished as failed in the time range.", thresholds=RED_AT_ONE), 4),
    (stat("Build time, median", 'histogram_quantile(0.5, sum by (le) (increase(%s[$__range])))' % dur,
          "Half of the passed builds ran for less than this, from first job starting to build finishing. Read from a histogram, so it is an estimate between two bucket edges.",
          unit="s"), 4),
    (stat("Build time, 90th percentile", 'histogram_quantile(0.9, sum by (le) (increase(%s[$__range])))' % dur,
          "Nine in ten passed builds ran for less than this. Estimated from a histogram.", unit="s"), 4),
    (stat("Wait to start, 90th percentile",
          'histogram_quantile(0.9, sum by (le) (increase(buildkite_build_wait_seconds_bucket{%s}[$__range])))' % P,
          "Nine in ten builds started within this long of being created.", unit="s", thresholds=WAIT_STEPS), 4),
], 5)
place([
    (series("Builds finished, by result",
            [target('sum by (state) (increase(%s[$__interval]))' % (fin % ""), "{{state}}", interval="15m")],
            "Each bar is the builds that finished in that interval, split by result.",
            bars=True, stack=True, overrides=STATE_OVERRIDES, decimals=0), 12),
    (series("Builds finished, by pipeline",
            [target('sum by (pipeline) (increase(%s[$__interval]))' % (fin % ""), "{{pipeline}}", interval="15m")],
            "Each bar is the builds that finished in that interval, split by pipeline.",
            bars=True, stack=True, decimals=0), 12),
], 8)
place([
    (series("Build time, median, by pipeline (trailing hour)",
            [target('histogram_quantile(0.5, sum by (le, pipeline) (increase(%s[1h])))' % dur, "{{pipeline}}")],
            "Median run time of passed builds over the hour before each point. Gaps mean no build passed in that hour.",
            unit="s"), 12),
    (series("Build time, 90th percentile, by pipeline (trailing hour)",
            [target('histogram_quantile(0.9, sum by (le, pipeline) (increase(%s[1h])))' % dur, "{{pipeline}}")],
            "90th-percentile run time of passed builds over the hour before each point.", unit="s"), 12),
], 8)
place([
    (series("Pass rate, by pipeline (trailing 3 hours)",
            [target('100 * sum by (pipeline) (increase(%s[3h])) / sum by (pipeline) (increase(%s[3h]))'
                    % (fin % ',state="passed"', fin % ',state=~"passed|failed"'), "{{pipeline}}")],
            "Passed builds as a share of passed and failed builds over the three hours before each point.",
            unit="percent", maxv=100), 12),
    (bars("Builds, by kind of branch", 'sum by (branch) (increase(%s[$__range])) > 0' % (fin % ""), "{{branch}}",
          "main is the pipeline's default branch; merge-queue is GitHub's merge queue; pr is a pull-request branch."), 6),
    (bars("Builds, by what started them", 'sum by (source) (increase(%s[$__range])) > 0' % (fin % ""), "{{source}}",
          "schedule is a Buildkite schedule, webhook is a push or pull request, ui and api are manual, trigger_job is another pipeline."), 6),
], 8)

# ---------------------------------------------------------------- Steps
row("Steps (selected pipelines, over the dashboard's time range)")
jdur = 'buildkite_job_duration_seconds_bucket{%s,state="passed"}' % P
jfin = 'buildkite_jobs_finished_total{%s%%s}' % P
place([
    (bars("Slowest steps, 90th-percentile run time",
          'topk(15, histogram_quantile(0.9, sum by (le, pipeline, step) (increase(%s[$__range]))))' % jdur,
          "{{pipeline}} / {{step}}", "The 15 steps whose passed runs took longest. Estimated from a histogram.",
          unit="s", decimals=None), 12),
    (bars("Failed steps",
          'topk(15, sum by (pipeline, step) (increase(%s[$__range])) > 0)' % (jfin % ',state=~"failed|timed_out"'),
          "{{pipeline}} / {{step}}", "Runs of each step that failed or timed out, including ones that were then retried.",
          color="red"), 6),
    (bars("Retried steps",
          'topk(15, sum by (pipeline, step, retry_type) (increase(buildkite_job_retries_total{%s}[$__range])) > 0)' % P,
          "{{pipeline}} / {{step}} ({{retry_type}})", "Runs of each step that were replaced by a retry, automatic or manual.",
          color="orange"), 6),
], 10)
place([
    (series("Step run time, median (trailing hour)",
            [target('histogram_quantile(0.5, sum by (le, pipeline, step) (increase(%s[1h])))' % jdur, "{{pipeline}} / {{step}}")],
            "Median run time of each step's passed runs over the hour before each point. Narrow the Pipeline filter to make this readable.",
            unit="s"), 12),
    (series("Agent time used, by pipeline",
            [target('sum by (pipeline) (increase(buildkite_job_duration_seconds_sum{%s}[$__interval]))' % P, "{{pipeline}}", interval="15m")],
            "Total job run time in each interval, split by pipeline. Jobs running at once add up, so this can exceed the interval.",
            unit="s", bars=True, stack=True), 12),
], 8)

# ---------------------------------------------------------------- Queues
row("Queues and agents (all pipelines)")
has_agents = "and on(queue) (buildkite_queues_total_agent_count > 0)"
place([
    (series("Jobs waiting for an agent, by queue",
            [target("buildkite_queues_scheduled_jobs_count", "{{queue}}")],
            "Jobs ready to run with no agent yet. From Buildkite's own collector, every 30 seconds.", decimals=0), 12),
    (series("Agents busy, by queue",
            [target("buildkite_queues_busy_agent_count %s" % has_agents, "{{queue}}")],
            "Agents running a job, for each queue that has agents.", decimals=0), 12),
], 8)
place([
    (series("Share of agents busy, by queue",
            [target("100 * buildkite_queues_busy_agent_count / (buildkite_queues_total_agent_count > 0)", "{{queue}}")],
            "Busy agents as a share of the queue's connected agents.", unit="percent", maxv=100,
            thresholds={"mode": "absolute", "steps": [{"color": "green", "value": None}, {"color": "yellow", "value": 80},
                                                      {"color": "red", "value": 95}]}), 12),
    (series("Wait for an agent, by queue (trailing hour)",
            [target('histogram_quantile(0.5, sum by (le, queue) (increase(buildkite_job_wait_seconds_bucket[1h])))', "{{queue}} median", ref="A"),
             target('histogram_quantile(0.9, sum by (le, queue) (increase(buildkite_job_wait_seconds_bucket[1h])))', "{{queue}} 90th percentile", ref="B")],
            "How long jobs were ready to run before an agent started them, over the hour before each point.",
            unit="s", thresholds=WAIT_STEPS), 12),
], 8)

# ---------------------------------------------------------------- Hosts
row("Agent hosts (all pipelines, over the dashboard's time range)")
place([
    (bars("Jobs run, by host", 'sum by (host) (increase(buildkite_jobs_by_host_total[$__range])) > 0', "{{host}}",
          "Jobs each agent host ran to the end, whatever the result."), 8),
    (bars("Failed jobs, by host",
          'sum by (host) (increase(buildkite_jobs_by_host_total{state=~"failed|timed_out"}[$__range])) > 0', "{{host}}",
          "Jobs that failed or timed out on each host. One host standing out suggests a problem with that host rather than the code.",
          color="red"), 8),
    (series("Job time, by host",
            [target('sum by (host) (increase(buildkite_job_run_seconds_by_host_total[$__interval]))', "{{host}}", interval="15m")],
            "Total job run time on each host in each interval.", unit="s", bars=True, stack=True), 8),
], 8)

# ---------------------------------------------------------------- Collectors
row("Collectors")
place([
    (stat("Builds data age", "time() - buildkite_exporter_last_success_timestamp_seconds",
          "Seconds since the build collector last read the Buildkite API. It reads once a minute.", unit="s",
          thresholds={"mode": "absolute", "steps": [{"color": "green", "value": None}, {"color": "yellow", "value": 180},
                                                    {"color": "red", "value": 600}]}), 6),
    (stat("Failed API reads (24h)", "increase(buildkite_exporter_poll_errors_total[24h])",
          "Times the build collector could not read the Buildkite API in the last day.", thresholds=RED_AT_ONE), 6),
    (stat("API requests left this minute", "buildkite_exporter_api_rate_limit_remaining",
          "What is left of Buildkite's 200-requests-a-minute limit for the collector's token after its last read.",
          thresholds={"mode": "absolute", "steps": [{"color": "red", "value": None}, {"color": "yellow", "value": 50},
                                                    {"color": "green", "value": 100}]}), 6),
    (stat("Collectors up", 'sum(up{job=~"buildkite|buildkite-agents"})',
          "Of the two collectors Prometheus reads (builds, and queues and agents), how many answered.",
          thresholds={"mode": "absolute", "steps": [{"color": "red", "value": None}, {"color": "green", "value": 2}]}), 6),
], 5)

dashboard = {
    "uid": "buildkite-pipelines", "title": "Buildkite Pipelines", "tags": ["buildkite", "ci"],
    "timezone": "browser", "schemaVersion": 39, "version": 1, "refresh": "1m", "editable": True,
    "time": {"from": "now-24h", "to": "now"},
    "description": "Builds, steps, queues and agents for the flunge Buildkite organisation. Build and step figures come from a collector on headcrash that reads the Buildkite API once a minute (Prometheus job buildkite); queue and agent figures come from Buildkite's buildkite-agent-metrics (job buildkite-agents). Totals start when the collector was installed.",
    "links": [{"title": "Buildkite", "type": "link", "url": ORG_URL, "targetBlank": True, "icon": "external link"}],
    "templating": {"list": [{
        "name": "pipeline", "label": "Pipeline", "type": "query", "datasource": DS,
        "query": {"query": "label_values(buildkite_pipeline_last_build_passed, pipeline)", "refId": "PipelineVariable"},
        "definition": "label_values(buildkite_pipeline_last_build_passed, pipeline)",
        "includeAll": True, "multi": True, "allValue": ".*", "refresh": 2, "sort": 1,
        "current": {"selected": True, "text": ["All"], "value": ["$__all"]}}]},
    "panels": panels,
}

# Check every query parses and runs.
bad = 0
for e in exprs:
    q = e.replace("$pipeline", ".*").replace("$__range", "6h").replace("$__interval", "15m")
    try:
        with urllib.request.urlopen("http://127.0.0.1:9090/api/v1/query?" + urllib.parse.urlencode({"query": q}), timeout=20) as r:
            d = json.load(r)
        n = len(d["data"]["result"])
        print(f"ok {n:3d} series | {e[:110]}")
    except urllib.error.HTTPError as err:
        bad += 1
        print(f"BAD {err.read().decode()[:200]} | {e}")
ids = [p["id"] for p in panels]
assert len(ids) == len(set(ids))
print(f"{len(panels)} panels, {len(exprs)} queries, {bad} bad")
if bad:
    sys.exit(1)
json.dump(dashboard, open(sys.argv[1], "w"), indent=1)
