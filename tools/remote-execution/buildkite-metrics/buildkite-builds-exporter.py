#!/usr/bin/env python3
"""Buildkite build and job figures for Prometheus.

Buildkite's own collector (buildkite-agent-metrics) reports queues and agents
but nothing about individual builds. This asks the Buildkite REST API once a
minute for the organisation's builds and keeps running totals: builds and jobs
finished, how long they ran, how long they waited for an agent, retries, and
which host ran what. It prints them in Prometheus text format on
127.0.0.1:9109/metrics.

It only reads. The API token (scopes read_builds and read_pipelines) is in
BK_TOKEN_FILE. Started by the user unit buildkite-builds-exporter.service.

Totals start at zero when the exporter starts; Prometheus copes with that.
The file BK_STATE_FILE only remembers which builds and jobs were already
counted, so a restart neither counts them twice nor loses the ones that
finished while it was down.

A new series is shown at 0 for one scrape before its first event is added.
Without that, Prometheus's increase() would not see the first event of a
series (most often the first failure of a step), because a series that is
born at 1 has nothing to increase from.
"""
import json, os, re, threading, time, urllib.error, urllib.parse, urllib.request
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, HTTPServer

HOME = os.path.expanduser("~")
ORG = os.environ.get("BK_ORG", "flunge")
TOKEN_FILE = os.environ.get("BK_TOKEN_FILE", f"{HOME}/buildkite-metrics/api-token")
STATE_FILE = os.environ.get("BK_STATE_FILE", f"{HOME}/buildkite-metrics/state.json")
LISTEN = os.environ.get("BK_LISTEN", "127.0.0.1:9109")
POLL_S = int(os.environ.get("BK_POLL_SECONDS", "60"))
API = f"https://api.buildkite.com/v2/organizations/{ORG}"

OVERLAP_S = 300          # each poll re-reads this much; the seen-sets drop repeats
MAX_CATCHUP_S = 24 * 3600  # after a long outage, count at most this far back
SEEN_KEEP_S = 7 * 24 * 3600
RECENT_BUILDS = 40
MAX_STEPS_PER_PIPELINE = 80

BUILD_BUCKETS = (30, 60, 120, 180, 300, 450, 600, 900, 1200, 1800, 2700, 3600, 5400, 7200)
JOB_BUCKETS = (5, 10, 20, 30, 60, 120, 180, 300, 450, 600, 900, 1200, 1800, 2700, 3600)
WAIT_BUCKETS = (1, 2, 5, 10, 20, 30, 60, 120, 300, 600, 1800, 3600)

JOB_DONE = {"passed", "failed", "canceled", "timed_out", "expired", "skipped", "broken"}
JOB_ACTIVE = ("scheduled", "assigned", "accepted", "running", "limited")
BUILD_ACTIVE = ("scheduled", "running", "failing", "canceling")

HELP = {
    "buildkite_builds_finished_total": ("counter", "Builds that finished, by pipeline, kind of branch, result and what started them."),
    "buildkite_build_duration_seconds": ("histogram", "Time from a build's first job starting to the build finishing."),
    "buildkite_build_wait_seconds": ("histogram", "Time from a build being created to it starting."),
    "buildkite_jobs_finished_total": ("counter", "Jobs that finished, by pipeline, step, result and queue."),
    "buildkite_job_duration_seconds": ("histogram", "Time a job ran on its agent."),
    "buildkite_job_wait_seconds": ("histogram", "Time a job was ready to run before an agent started it."),
    "buildkite_job_retries_total": ("counter", "Jobs that were replaced by a retry, by pipeline, step and kind of retry."),
    "buildkite_jobs_by_host_total": ("counter", "Jobs that finished, by the host that ran them."),
    "buildkite_job_run_seconds_by_host_total": ("counter", "Seconds of job run time, by the host that ran them."),
}

lock = threading.Lock()
series = {}        # (metric, labels) -> float, or a list for histograms
exposed = set()    # series keys that a scrape has already shown
pending = []       # (kind, metric, labels, value, buckets) not yet added
gauges = {}        # metric -> (help, {labels: value}); replaced on every poll
known_active = set()   # (queue) and (pipeline) seen, so their gauges drop to 0, not vanish
status = {"up": 0, "last_success": 0.0, "errors": 0, "rate_remaining": -1, "polls": 0}
recent = {}        # build id -> row for the recent-builds table
last_state = {}    # (pipeline, branch kind) -> (passed 1/0, finished timestamp)
step_names = {}    # pipeline -> set of step labels, to cap how many there can be


def ts(s):
    if not s:
        return None
    try:
        return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()
    except ValueError:
        return None


def iso(t):
    return datetime.fromtimestamp(t, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def api(url):
    """Fetches every page of a list endpoint. Returns the items."""
    token = open(TOKEN_FILE).read().strip()
    items, pages = [], 0
    while url and pages < 30:
        req = urllib.request.Request(url, headers={"Authorization": f"Bearer {token}"})
        with urllib.request.urlopen(req, timeout=30) as r:
            items += json.load(r)
            remaining = r.headers.get("RateLimit-Remaining")
            if remaining and remaining.isdigit():
                status["rate_remaining"] = int(remaining)
            link = r.headers.get("Link") or ""
        m = re.search(r'<([^>]+)>;\s*rel="next"', link)
        url = m.group(1) if m else None
        pages += 1
    return items


def builds_url(**params):
    q = [("per_page", "100"), ("include_retried_jobs", "true")]
    for k, v in params.items():
        q += [(k, x) for x in v] if isinstance(v, (list, tuple)) else [(k, v)]
    return f"{API}/builds?{urllib.parse.urlencode(q)}"


def branch_kind(b):
    branch = b.get("branch") or ""
    if branch.startswith("gh-readonly-queue/") or b.get("merge_queue"):
        return "merge-queue"
    if branch == ((b.get("pipeline") or {}).get("default_branch") or "main"):
        return "main"
    if b.get("pull_request"):
        return "pr"
    return "other"


def step_label(pipeline, j):
    label = j.get("step_key")
    if not label:
        name = j.get("name") or ""
        label = re.sub(r":[a-z0-9_+-]+:", "", name).strip() or name.strip(": ") or "unnamed"
    label = label[:60]
    names = step_names.setdefault(pipeline, set())
    if label not in names and len(names) >= MAX_STEPS_PER_PIPELINE:
        return "other"
    names.add(label)
    return label


def queue_of(j):
    for rule in j.get("agent_query_rules") or []:
        if rule.startswith("queue="):
            return rule[6:]
    return "default"


def host_of(j):
    host = ((j.get("agent") or {}).get("hostname") or "").lower()
    return host.split(".")[0] or "none"


def count(metric, labels, value=1.0):
    pending.append(("c", metric, tuple(sorted(labels.items())), float(value), None))


def observe(metric, labels, value, buckets):
    pending.append(("h", metric, tuple(sorted(labels.items())), float(value), buckets))


def record_job(pipeline, j):
    step, state, queue = step_label(pipeline, j), j.get("state") or "unknown", queue_of(j)
    if j.get("soft_failed"):
        state = "soft_failed"
    count("buildkite_jobs_finished_total", {"pipeline": pipeline, "step": step, "state": state, "queue": queue})
    started, finished, runnable = ts(j.get("started_at")), ts(j.get("finished_at")), ts(j.get("runnable_at"))
    if started and finished and finished >= started:
        observe("buildkite_job_duration_seconds", {"pipeline": pipeline, "step": step, "state": state},
                finished - started, JOB_BUCKETS)
        host = host_of(j)
        count("buildkite_jobs_by_host_total", {"host": host, "state": state})
        count("buildkite_job_run_seconds_by_host_total", {"host": host}, finished - started)
    if runnable and started and started >= runnable:
        observe("buildkite_job_wait_seconds", {"queue": queue}, started - runnable, WAIT_BUCKETS)
    if j.get("retried"):
        count("buildkite_job_retries_total",
              {"pipeline": pipeline, "step": step, "retry_type": j.get("retry_type") or "unknown"})


def record_build(pipeline, b):
    kind, state = branch_kind(b), b.get("state") or "unknown"
    count("buildkite_builds_finished_total",
          {"pipeline": pipeline, "branch": kind, "state": state, "source": b.get("source") or "unknown"})
    created, started, finished = ts(b.get("created_at")), ts(b.get("started_at")), ts(b.get("finished_at"))
    if started and finished and finished >= started:
        observe("buildkite_build_duration_seconds", {"pipeline": pipeline, "branch": kind, "state": state},
                finished - started, BUILD_BUCKETS)
    if created and started and started >= created:
        observe("buildkite_build_wait_seconds", {"pipeline": pipeline, "branch": kind}, started - created, WAIT_BUCKETS)


def note_build(pipeline, b):
    """Remembers a finished build for the recent-builds table and the last-result gauges."""
    finished = ts(b.get("finished_at"))
    if not finished:
        return
    kind, state = branch_kind(b), b.get("state") or "unknown"
    started = ts(b.get("started_at"))
    failed = sorted({step_label(pipeline, j) for j in b.get("jobs") or []
                     if j.get("type") == "script" and j.get("state") in ("failed", "timed_out")
                     and not j.get("soft_failed") and not j.get("retried")})
    recent[b["id"]] = {
        "finished": finished,
        "labels": {
            "pipeline": pipeline, "number": str(b.get("number")), "branch": (b.get("branch") or "")[:60],
            "kind": kind, "state": state, "source": b.get("source") or "unknown",
            "commit": (b.get("commit") or "")[:10],
            "message": ((b.get("message") or "").splitlines() or [""])[0][:70],
            "failed_steps": ", ".join(failed)[:120],
            "duration_s": str(int(finished - started)) if started and finished >= started else "",
        },
    }
    for old in sorted(recent, key=lambda i: recent[i]["finished"])[:-RECENT_BUILDS]:
        del recent[old]
    if state in ("passed", "blocked", "failed"):
        prev = last_state.get((pipeline, kind))
        if not prev or finished >= prev[1]:
            last_state[(pipeline, kind)] = (0 if state == "failed" else 1, finished)


def load_state():
    try:
        with open(STATE_FILE) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def save_state(state):
    tmp = STATE_FILE + ".tmp"
    with open(tmp, "w") as f:
        json.dump(state, f)
    os.replace(tmp, STATE_FILE)


def poll(state, seeding):
    """One pass over the finished and the active builds.

    When seeding (the very first run, with no state file) everything found is
    marked as already counted, so the totals start from now.
    """
    now = time.time()
    since = max(state["last_poll"] - OVERLAP_S, now - MAX_CATCHUP_S)
    finished = api(builds_url(finished_from=iso(since)))
    active = api(builds_url(**{"state[]": list(BUILD_ACTIVE)}))
    seen_jobs, seen_builds = state["seen_jobs"], state["seen_builds"]

    build_gauge, job_gauge, oldest = {}, {}, {}
    with lock:
        for b in finished + active:
            pipeline = (b.get("pipeline") or {}).get("slug") or "unknown"
            for j in b.get("jobs") or []:
                if j.get("type") != "script" or j.get("state") not in JOB_DONE or j["id"] in seen_jobs:
                    continue
                seen_jobs[j["id"]] = now
                if not seeding:
                    record_job(pipeline, j)
            if b.get("finished_at"):
                key = f'{b["id"]}:{b["finished_at"]}'
                if key not in seen_builds:
                    seen_builds[key] = now
                    if not seeding:
                        record_build(pipeline, b)
                note_build(pipeline, b)

        for b in active:
            pipeline = (b.get("pipeline") or {}).get("slug") or "unknown"
            state_ = b.get("state")
            if state_ in BUILD_ACTIVE:
                known_active.add(("pipeline", pipeline))
                build_gauge[(pipeline, state_)] = build_gauge.get((pipeline, state_), 0) + 1
            for j in b.get("jobs") or []:
                if j.get("type") != "script" or j.get("state") not in JOB_ACTIVE:
                    continue
                queue = queue_of(j)
                known_active.add(("queue", queue))
                job_gauge[(queue, j["state"])] = job_gauge.get((queue, j["state"]), 0) + 1
                runnable = ts(j.get("runnable_at"))
                if j["state"] == "scheduled" and runnable:
                    oldest[queue] = max(oldest.get(queue, 0), now - runnable)

        for what, name in known_active:
            if what == "pipeline":
                for s in BUILD_ACTIVE:
                    build_gauge.setdefault((name, s), 0)
            else:
                for s in JOB_ACTIVE:
                    job_gauge.setdefault((name, s), 0)
                oldest.setdefault(name, 0)

        gauges["buildkite_builds_active"] = (
            "Builds not yet finished, by pipeline and state.",
            {(("pipeline", p), ("state", s)): v for (p, s), v in build_gauge.items()})
        gauges["buildkite_jobs_active"] = (
            "Jobs not yet finished, by queue and state. 'scheduled' means waiting for an agent.",
            {(("queue", q), ("state", s)): v for (q, s), v in job_gauge.items()})
        gauges["buildkite_oldest_waiting_job_age_seconds"] = (
            "How long the longest-waiting job in the queue has been ready to run.",
            {(("queue", q),): round(v, 1) for q, v in oldest.items()})
        gauges["buildkite_pipeline_last_build_passed"] = (
            "1 if the pipeline's latest finished build on this kind of branch passed, 0 if it failed.",
            {(("branch", k), ("pipeline", p)): v[0] for (p, k), v in last_state.items()})
        gauges["buildkite_pipeline_last_build_finished_timestamp_seconds"] = (
            "When the pipeline's latest passed or failed build on this kind of branch finished.",
            {(("branch", k), ("pipeline", p)): round(v[1]) for (p, k), v in last_state.items()})
        gauges["buildkite_recent_build_finished_timestamp_seconds"] = (
            f"When each of the last {RECENT_BUILDS} finished builds finished; the labels describe the build.",
            {tuple(sorted(r["labels"].items())): round(r["finished"]) for r in recent.values()})

    for seen in (seen_jobs, seen_builds):
        for k in [k for k, t in seen.items() if now - t > SEEN_KEEP_S]:
            del seen[k]
    state["last_poll"] = now
    save_state(state)


def poll_loop():
    state = load_state()
    seeding = state is None
    if seeding:
        # Look back a day so the recent-builds table and last-result gauges are
        # filled in, without counting any of it.
        state = {"last_poll": time.time() - MAX_CATCHUP_S + OVERLAP_S, "seen_jobs": {}, "seen_builds": {}}
    while True:
        started = time.time()
        try:
            poll(state, seeding)
            seeding = False
            status.update(up=1, last_success=time.time())
        except Exception as e:  # keep serving the last figures; say so in the metrics
            status["up"] = 0
            status["errors"] += 1
            print(f"poll failed: {type(e).__name__}: {e}", flush=True)
        status["polls"] += 1
        time.sleep(max(5, POLL_S - (time.time() - started)))


def esc(v):
    return str(v).replace("\\", "\\\\").replace('"', '\\"').replace("\n", " ")


def fmt(labels, extra=()):
    pairs = list(labels) + list(extra)
    return "{" + ",".join(f'{k}="{esc(v)}"' for k, v in pairs) + "}" if pairs else ""


def num(v):
    return repr(int(v)) if float(v).is_integer() else repr(round(v, 3))


def render():
    with lock:
        # Add what is waiting, but only to series a scrape has already shown;
        # a brand-new series is created at zero now and filled on the next scrape.
        later = []
        for kind, metric, labels, value, buckets in pending:
            key = (metric, labels)
            if key not in series:
                series[key] = 0.0 if kind == "c" else {"buckets": buckets, "counts": [0] * len(buckets), "sum": 0.0, "count": 0}
            if key not in exposed:
                later.append((kind, metric, labels, value, buckets))
            elif kind == "c":
                series[key] += value
            else:
                h = series[key]
                for i, le in enumerate(h["buckets"]):
                    if value <= le:
                        h["counts"][i] += 1
                h["sum"] += value
                h["count"] += 1
        pending[:] = later

        out = []
        for metric in sorted({m for m, _ in series}):
            kind, help_ = HELP[metric]
            out += [f"# HELP {metric} {help_}", f"# TYPE {metric} {kind}"]
            for (m, labels), v in sorted((k, v) for k, v in series.items() if k[0] == metric):
                if kind == "counter":
                    out.append(f"{metric}{fmt(labels)} {num(v)}")
                else:
                    for le, c in zip(v["buckets"], v["counts"]):
                        out.append(f'{metric}_bucket{fmt(labels, [("le", le)])} {c}')
                    out.append(f'{metric}_bucket{fmt(labels, [("le", "+Inf")])} {v["count"]}')
                    out.append(f"{metric}_sum{fmt(labels)} {num(v['sum'])}")
                    out.append(f"{metric}_count{fmt(labels)} {v['count']}")
                exposed.add((m, labels))
        for metric, (help_, values) in sorted(gauges.items()):
            out += [f"# HELP {metric} {help_}", f"# TYPE {metric} gauge"]
            out += [f"{metric}{fmt(labels)} {num(v)}" for labels, v in sorted(values.items())]
        for metric, help_, value in (
                ("buildkite_exporter_up", "1 if the last poll of the Buildkite API worked.", status["up"]),
                ("buildkite_exporter_last_success_timestamp_seconds", "When the Buildkite API was last read.", round(status["last_success"])),
                ("buildkite_exporter_api_rate_limit_remaining", "Requests left in the API's current rate-limit window (-1: not known).", status["rate_remaining"])):
            out += [f"# HELP {metric} {help_}", f"# TYPE {metric} gauge", f"{metric} {value}"]
        out += ["# HELP buildkite_exporter_poll_errors_total Polls of the Buildkite API that failed.",
                "# TYPE buildkite_exporter_poll_errors_total counter",
                f"buildkite_exporter_poll_errors_total {status['errors']}"]
        return "\n".join(out) + "\n"


class H(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.split("?")[0] != "/metrics":
            self.send_response(404)
            self.end_headers()
            return
        body = render().encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; version=0.0.4; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *a):
        pass


if __name__ == "__main__":
    threading.Thread(target=poll_loop, daemon=True).start()
    host, port = LISTEN.rsplit(":", 1)
    HTTPServer((host, int(port)), H).serve_forever()
