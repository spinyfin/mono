#!/bin/bash
# hub-health.sh -- is the NativeLink hub scheduling, or only running?
#
# A hub can accept connections, answer its status page and still finish no
# action. On 2026-11-18 one did for hours: it timed operations out, evicted
# the workers they ran on, the workers reconnected, and it started again,
# while every Bazel client waited without an error. Nothing reported it. This
# check does, and it reports the two states that look the same from a client:
# workers that are gone, and a queue that does not move although workers are
# free.
#
# It runs on the hub's host once a minute (nativelink-macos-hub-health.timer)
# and prints one line. Exit status: 0 healthy, 1 unhealthy, 2 the check could
# not run. The unit therefore shows as failed while the hub is unhealthy, and
# NL_HEALTH_ALERT_CMD, if set, runs when the state changes. The check never
# restarts or stops anything: ../README.md, "Recovery", is for a person.
#
#   hub-health.sh --journal-unit <unit>   read the hub's log from the system journal
#                                         (--quiet, so an empty window is
#                                         silence and not "-- No entries --")
#   hub-health.sh --log-file <path>       read it from a file
#
# The log has to be NativeLink's JSON format (NL_LOG=json, set by
# nativelink-macos-hub.service): one event per line, with its own timestamp.
#
# Environment. The first is the hub's own setting, from hub.env (rendered from
# release/hub.json); the others are optional and belong in release/hub.json
# under health_env so hub.env renders them deterministically.
#
#   NL_HUB_ADMIN_LISTEN         127.0.0.1:<port>, as in hub.json5.
#   NL_HEALTH_EXPECTED_WORKERS  How many static workers the pool requires. Fewer
#                               connected is unhealthy. Unset: derived from
#                               NL_HEALTH_STATIC_WORKERS when set; otherwise
#                               only none at all is unhealthy.
#   NL_HEALTH_STATIC_WORKERS    Comma-separated required static worker-host
#                               identities (rendered from hosts.json when
#                               elastic workers are configured).
#   NL_HEALTH_EPHEMERAL_WORKERS Comma-separated approved elastic worker-host
#                               identities (each must advertise worker-host and
#                               worker_tier=spot; optional capacity never counts
#                               toward required static workers).
#   NL_HEALTH_EPHEMERAL_WORKERS_ENABLED
#                               Runtime rollback switch (1 default; 0 restores
#                               prior static-only counting and log rules).
#   NL_HEALTH_ALERT_CMD         Run with `sh -c` when the hub becomes unhealthy,
#                               when it recovers, and when the check cannot run.
#                               It gets the line this script prints in
#                               NL_HEALTH_LINE and "unhealthy", "healthy" or
#                               "error" in NL_HEALTH_STATE.
#   NL_HEALTH_STATE_FILE        Where the last state is kept between runs.
#                               Default: health.state next to this script.
#
# The limits. Each is what an ordinary day does not reach; the reasons are in
# ../README.md, "Health check".
#
#   NL_HEALTH_WINDOW_S            600  How far back the log is read.
#   NL_HEALTH_MAX_FORCED_EVICTIONS  2  Workers evicted in the window for being
#                                      silent or for not acknowledging a kill.
#                                      A worker that disconnects by itself (a
#                                      restart) is not counted.
#   NL_HEALTH_MAX_OPERATION_TIMEOUTS 4 Actions the scheduler timed out.
#   NL_HEALTH_MAX_LOST_RESULTS      4  Actions queued again because their
#                                      worker no longer had them.
#   NL_HEALTH_MAX_QUEUE_AGE_S     300  Age of the oldest queued action while
#                                      some worker has free capacity for it.
set -u

# The scheduler's name in hub.json5; the admin API is addressed by it.
SCHEDULER_NAME="MAIN_SCHEDULER"
# How long the hub gets to answer one request. Its own check of a store gives
# up after 5 s and then answers 503, so a hub that says nothing for 10 s is
# not answering at all.
REQUEST_TIMEOUT_S=10

# Set before any die() so a repeating configuration error (a missing
# NL_HUB_ADMIN_LISTEN, a bad argument) alerts once, not every minute. The
# default lives next to this script on the hub; tests pass NL_HEALTH_STATE_FILE.
state_file="${NL_HEALTH_STATE_FILE:-$(dirname "${BASH_SOURCE[0]}")/health.state}"

die() {
  echo "hub-health: error: $*" >&2
  # A check that could not run is as much a signal as an unhealthy hub.
  # state_file is set before argument and environment validation, so every
  # die() goes through the same dedup path as an unhealthy verdict.
  if [[ -n "${NL_HEALTH_ALERT_CMD:-}" ]]; then
    previous=healthy
    if [[ -n "${state_file:-}" ]]; then
      previous="$(cat "$state_file" 2> /dev/null || echo healthy)"
    fi
    if [[ "$previous" != "error" ]]; then
      if [[ -n "${state_file:-}" ]]; then
        echo error > "$state_file" 2> /dev/null || true
      fi
      NL_HEALTH_LINE="hub-health: error: $*" NL_HEALTH_STATE="error" sh -c "$NL_HEALTH_ALERT_CMD" ||
        echo "hub-health: warning: NL_HEALTH_ALERT_CMD failed" >&2
    fi
  fi
  exit 2
}

source_kind=""
source_arg=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --journal-unit | --log-file)
      [[ $# -ge 2 ]] || die "$1 needs a value"
      source_kind="$1"
      source_arg="$2"
      shift 2
      ;;
    *) die "unknown argument: $1" ;;
  esac
done
[[ -n "$source_kind" ]] || die "one of --journal-unit or --log-file is required"
[[ -n "${NL_HUB_ADMIN_LISTEN:-}" ]] || die "NL_HUB_ADMIN_LISTEN is not set"

window_s="${NL_HEALTH_WINDOW_S:-600}"
max_forced_evictions="${NL_HEALTH_MAX_FORCED_EVICTIONS:-2}"
max_operation_timeouts="${NL_HEALTH_MAX_OPERATION_TIMEOUTS:-4}"
max_lost_results="${NL_HEALTH_MAX_LOST_RESULTS:-4}"
max_queue_age_s="${NL_HEALTH_MAX_QUEUE_AGE_S:-300}"
expected_workers="${NL_HEALTH_EXPECTED_WORKERS:-}"
static_workers_csv="${NL_HEALTH_STATIC_WORKERS:-}"
ephemeral_workers_csv="${NL_HEALTH_EPHEMERAL_WORKERS:-}"
ephemeral_enabled="${NL_HEALTH_EPHEMERAL_WORKERS_ENABLED:-1}"
[[ "$ephemeral_enabled" == "0" || "$ephemeral_enabled" == "1" ]] ||
  die "NL_HEALTH_EPHEMERAL_WORKERS_ENABLED must be 0 or 1: '${ephemeral_enabled}'"
for value in "$window_s" "$max_forced_evictions" "$max_operation_timeouts" "$max_lost_results" "$max_queue_age_s" "${expected_workers:-0}"; do
  [[ "$value" =~ ^[0-9]+$ ]] || die "a limit is not a whole number: '$value'"
done
if [[ "$ephemeral_enabled" == "1" && ( -n "$static_workers_csv" || -n "$ephemeral_workers_csv" ) ]]; then
  derived_expected="$(
    python3 -c '
import re, sys

exp_raw, static_raw, eph_raw = sys.argv[1], sys.argv[2], sys.argv[3]
pat = re.compile(r"[a-z][a-z0-9-]*")

def parse_csv(raw, label):
    if not raw:
        return []
    items = raw.split(",")
    seen = set()
    for item in items:
        if not pat.fullmatch(item) or item in seen:
            sys.stderr.write(f"invalid or duplicate {label} entry: {item!r}\n")
            sys.exit(1)
        seen.add(item)
    return items

static_list = parse_csv(static_raw, "NL_HEALTH_STATIC_WORKERS")
eph_list = parse_csv(eph_raw, "NL_HEALTH_EPHEMERAL_WORKERS")
overlap = sorted(set(static_list) & set(eph_list))
if overlap:
    sys.stderr.write(f"NL_HEALTH_STATIC_WORKERS and NL_HEALTH_EPHEMERAL_WORKERS overlap: {overlap}\n")
    sys.exit(1)
if static_list:
    if exp_raw and int(exp_raw) != len(static_list):
        sys.stderr.write(
            f"NL_HEALTH_EXPECTED_WORKERS ({exp_raw}) differs from NL_HEALTH_STATIC_WORKERS count ({len(static_list)})\n"
        )
        sys.exit(1)
    print(len(static_list))
else:
    print(exp_raw)
' "$expected_workers" "$static_workers_csv" "$ephemeral_workers_csv" 2>&1
  )" || die "$derived_expected"
  expected_workers="$derived_expected"
fi

admin="http://${NL_HUB_ADMIN_LISTEN}"
now_s="$(date +%s)"

problems=()

# ---------------------------------------------------------------------------
# 1. Does the hub answer, and does it think its stores work?
# ---------------------------------------------------------------------------

# http_get <path> <body file>: prints the HTTP status, 000 for no answer.
http_get() {
  curl --silent --max-time "$REQUEST_TIMEOUT_S" --output "$2" --write-out '%{http_code}' "${admin}$1" 2> /dev/null || true
}

# An explicit template: given none, the mktemp macOS ships ignores TMPDIR.
scratch="$(mktemp -d "${TMPDIR:-/tmp}/hub-health.XXXXXX")" || die "could not create a temporary directory"
trap 'rm -rf "$scratch"' EXIT

answers=1
status_code="$(http_get /status "$scratch/status")"
case "$status_code" in
  200) ;;
  503) problems+=("the hub reports a failed or stalled store (its status page answers 503)") ;;
  000 | "")
    answers=0
    problems+=("the hub did not answer a status request within ${REQUEST_TIMEOUT_S}s")
    ;;
  *) problems+=("the hub's status page answered HTTP ${status_code}") ;;
esac

# ---------------------------------------------------------------------------
# 2. Workers and queue, from the admin API.
# ---------------------------------------------------------------------------

workers="?"
busy_slots="?"
total_slots="?"
free_slots=0
schedulable_free_slots=0
spot_workers=0
spot_busy_slots=0
spot_total_slots=0
queued="?"
oldest_queued_s=0
oldest_need=1
schedulable=0
if [[ "$answers" == 1 ]]; then
  workers_code="$(http_get "/admin/scheduler/${SCHEDULER_NAME}/workers" "$scratch/workers")"
  demand_code="$(http_get "/admin/scheduler/${SCHEDULER_NAME}/demand" "$scratch/demand")"
  if [[ "$workers_code" != 200 || "$demand_code" != 200 ]]; then
    problems+=("the hub's admin API did not answer (workers: HTTP ${workers_code:-000}, queue: HTTP ${demand_code:-000})")
  else
    # Free capacity is min(unused slots, available cpu_count): a 4-CPU action
    # counts as one running_actions entry and still occupies 4 CPUs. Compare
    # that against the oldest queued action's cpu_count so 1-3 leftover CPUs
    # next to a 4-CPU wait are "waiting for CPUs", not a stuck scheduler.
    # python3 -c, not a here-document: macOS bash writes those outside TMPDIR.
    if ! python3 -c '
import json, re, sys

def as_int(value, default):
    try:
        return int(value)
    except (TypeError, ValueError):
        return default

HOST_RE = re.compile(r"[a-z][a-z0-9-]*")
UUID_ID_RE = re.compile(
    r"^([a-z][a-z0-9-]*)-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
)
NAMED_ID_RE = re.compile(r"^([a-z][a-z0-9-]*)-worker-[A-Za-z0-9_]+$")
TOKEN_ID_RE = re.compile(r"^([a-z][a-z0-9-]*)-[0-9a-f]+$")

def parse_id_host(wid):
    if not isinstance(wid, str) or not wid:
        return None, False
    for pat in (UUID_ID_RE, NAMED_ID_RE):
        m = pat.match(wid)
        if m:
            return m.group(1), True
    m = TOKEN_ID_RE.match(wid)
    if m:
        return m.group(1), False
    return None, False

workers = json.load(open(sys.argv[1]))
demand = json.load(open(sys.argv[2]))
ephemeral_enabled = sys.argv[3] == "1"
expected_static = {x for x in sys.argv[4].split(",") if x} if ephemeral_enabled else set()
approved_ephemeral = {x for x in sys.argv[5].split(",") if x} if ephemeral_enabled else set()
expected_count = as_int(sys.argv[6], 0) if sys.argv[6] else None
problems_out = open(sys.argv[7], "w")

queued = len(demand)
oldest_ms = 0
oldest_need = 1
oldest_props = {}
if demand:
    oldest = min(demand, key=lambda action: as_int(action.get("queued_since_ms"), 0))
    oldest_ms = as_int(oldest.get("queued_since_ms"), 0)
    oldest_props = oldest.get("platform_properties") or {}
    oldest_need = max(1, as_int(oldest_props.get("cpu_count"), 1))

if not ephemeral_enabled:
    n = busy = total = free = 0
    caps = []
    for worker in workers:
        running = as_int(worker.get("running_actions"), 0)
        max_tasks = as_int(worker.get("max_inflight_tasks"), 0)
        n += 1
        busy += running
        total += max_tasks
        slot_free = max(0, max_tasks - running)
        available = as_int((worker.get("available_platform_properties") or {}).get("cpu_count"), slot_free)
        cap = min(slot_free, max(0, available))
        if worker.get("is_paused") is False and worker.get("is_draining") is False:
            free += cap
            caps.append(cap)
    schedulable = sum(1 for cap in caps if cap >= oldest_need) if demand else 0
    if n == 0:
        problems_out.write("no worker is connected\n")
    elif expected_count is not None and n < expected_count:
        problems_out.write(f"{n} of {expected_count} workers are connected\n")
    print(n, busy, total, free, queued, oldest_ms, oldest_need, schedulable, free, 0, 0, 0)
    sys.exit(0)

oldest_os = oldest_props.get("OSFamily") if isinstance(oldest_props.get("OSFamily"), str) else ""
oldest_local_only = (
    oldest_props.get("local_only") if isinstance(oldest_props.get("local_only"), str) else ""
)
oldest_pin = (
    oldest_props.get("worker-host") if isinstance(oldest_props.get("worker-host"), str) else ""
)

def can_schedule_oldest(props, host, is_spot):
    if not demand:
        return False
    w_os = props.get("OSFamily") if isinstance(props.get("OSFamily"), str) else ""
    if oldest_os and w_os and oldest_os != w_os:
        return False
    if oldest_local_only:
        if is_spot:
            return False
        if "local_only" in props and props.get("local_only") != oldest_local_only:
            return False
    if oldest_pin and host and oldest_pin != host:
        return False
    return True

known_hosts = expected_static | approved_ephemeral
n = busy = total = free = schedulable = schedulable_free = 0
spot_n = spot_busy = spot_total = 0
seen_static = set()
seen_ephemeral = set()
worker_problems = []

for worker in workers:
    running = as_int(worker.get("running_actions"), 0)
    max_tasks = as_int(worker.get("max_inflight_tasks"), 0)
    slot_free = max(0, max_tasks - running)
    available = as_int((worker.get("available_platform_properties") or {}).get("cpu_count"), slot_free)
    cap = min(slot_free, max(0, available))
    active = worker.get("is_paused") is False and worker.get("is_draining") is False

    props = worker.get("platform_properties") or {}
    wid = worker.get("id") if isinstance(worker.get("id"), str) else ""
    id_host, id_structured = parse_id_host(wid)
    has_prop_host = "worker-host" in props
    raw_prop_host = props.get("worker-host")
    if has_prop_host:
        if not isinstance(raw_prop_host, str) or not HOST_RE.fullmatch(raw_prop_host):
            worker_problems.append(
                f"worker {wid or '\''unknown'\''} has invalid worker-host {raw_prop_host!r}"
            )
            continue
        prop_host = raw_prop_host
        host = prop_host
    else:
        prop_host = ""
        host = id_host or ""

    if (
        prop_host
        and id_host
        and (id_structured or id_host in known_hosts)
        and id_host != prop_host
    ):
        worker_problems.append(f"worker {prop_host} has mismatched worker id {wid}")
        continue

    has_tier = "worker_tier" in props
    raw_tier = props.get("worker_tier")

    if host and host in approved_ephemeral:
        if prop_host != host or id_host != host:
            worker_problems.append(
                f"ephemeral worker {host} must declare matching worker-host and worker id ({wid or '\''missing'\''})"
            )
            continue
        if raw_tier != "spot":
            worker_problems.append(
                f"ephemeral worker {host} reported worker_tier={raw_tier!r} (expected '\''spot'\'')"
            )
            continue
        if host in seen_ephemeral:
            worker_problems.append(f"duplicate ephemeral worker registration for {host}")
            continue
        seen_ephemeral.add(host)
        spot_n += 1
        spot_busy += running
        spot_total += max_tasks
        if active and can_schedule_oldest(props, host, is_spot=True):
            schedulable_free += cap
            if cap >= oldest_need:
                schedulable += 1
        continue

    if has_tier and raw_tier != "local":
        label = host or wid or "unknown"
        if raw_tier == "spot":
            if host in expected_static:
                worker_problems.append(f"static worker {host} reported worker_tier='\''spot'\''")
            else:
                worker_problems.append(f"unapproved spot worker connected: {label}")
        else:
            worker_problems.append(f"worker {label} reported invalid worker_tier={raw_tier!r}")
        continue

    if expected_static and (not host or host not in expected_static):
        worker_problems.append(f"unexpected worker connected: {host or wid or '\''unknown'\''}")
        continue

    if host and host in seen_static:
        worker_problems.append(f"duplicate worker registration for {host}")
        continue
    if host:
        seen_static.add(host)

    n += 1
    busy += running
    total += max_tasks
    if active:
        free += cap
        if can_schedule_oldest(props, host, is_spot=False):
            schedulable_free += cap
            if cap >= oldest_need:
                schedulable += 1

if n == 0:
    if spot_n > 0:
        problems_out.write("no static worker is connected\n")
    else:
        problems_out.write("no worker is connected\n")
elif expected_static and seen_static != expected_static:
    missing = ", ".join(sorted(expected_static - seen_static))
    problems_out.write(f"{n} of {len(expected_static)} workers are connected (missing: {missing})\n")
elif expected_count is not None and n < expected_count:
    problems_out.write(f"{n} of {expected_count} workers are connected\n")

for item in worker_problems:
    problems_out.write(item + "\n")

print(n, busy, total, free, queued, oldest_ms, oldest_need, schedulable, schedulable_free, spot_n, spot_busy, spot_total)
' "$scratch/workers" "$scratch/demand" "$ephemeral_enabled" "$static_workers_csv" "$ephemeral_workers_csv" "$expected_workers" "$scratch/worker-problems" > "$scratch/capacity"
    then
      die "could not parse the hub's worker and queue listings"
    fi
    read -r workers busy_slots total_slots free_slots queued oldest_queued_ms oldest_need schedulable schedulable_free_slots spot_workers spot_busy_slots spot_total_slots < "$scratch/capacity"
    while IFS= read -r wprob; do
      [[ -n "$wprob" ]] && problems+=("$wprob")
    done < "$scratch/worker-problems"
    if ((queued > 0)); then
      oldest_queued_s=$((now_s - oldest_queued_ms / 1000))
      ((oldest_queued_s >= 0)) || oldest_queued_s=0
    fi

    if ((queued > 0 && schedulable > 0 && oldest_queued_s > max_queue_age_s)); then
      problems+=("${queued} actions are queued, the oldest for ${oldest_queued_s}s, while ${schedulable_free_slots} slots are free (limit ${max_queue_age_s}s)")
    fi
  fi
fi

# ---------------------------------------------------------------------------
# 3. What the scheduler did in the window, from its log.
# ---------------------------------------------------------------------------

read_log() {
  case "$source_kind" in
    --journal-unit) journalctl --quiet --unit "$source_arg" --since "-${window_s}s" --output cat --no-pager ;;
    --log-file) cat "$source_arg" ;;
  esac
}

# Timestamps are UTC, in a form that sorts as text, so "in the window" is a
# string comparison. GNU date and the BSD one spell "this many seconds ago"
# differently.
since_s=$((now_s - window_s))
since="$(date -u -d "@${since_s}" '+%Y-%m-%dT%H:%M:%S' 2> /dev/null || date -u -r "${since_s}" '+%Y-%m-%dT%H:%M:%S')" ||
  die "could not work out the start of the window"

# Read through a process substitution, as the listings above are: a here-string
# needs a temporary file outside TMPDIR on the bash macOS ships, which the
# sandbox the tests run in does not allow.
read -r raw_lines log_events log_lines forced_evictions spot_evictions operation_timeouts lost_results < <(
  read_log 2> "$scratch/log-error" | awk -v since="$since" -v eph_enabled="$ephemeral_enabled" -v eph_csv="$ephemeral_workers_csv" '
    BEGIN {
      if (eph_enabled == "1" && eph_csv != "") {
        n_eph = split(eph_csv, eph_items, ",")
        for (i = 1; i <= n_eph; i++) {
          if (eph_items[i] != "") approved_eph[eph_items[i]] = 1
        }
      }
    }
    function worker_id_host(line,    wid, segs, n_seg, tail) {
      if (!match(line, /"worker_id":"[a-z][a-z0-9-]*-[^"]+"/)) return ""
      wid = substr(line, RSTART + 13, RLENGTH - 14)
      if (match(wid, /-[0-9a-f]+-[0-9a-f]+-[0-9a-f]+-[0-9a-f]+-[0-9a-f]+$/) && RLENGTH == 37) {
        tail = substr(wid, RSTART + 1)
        n_seg = split(tail, segs, "-")
        if (n_seg == 5 && length(segs[1]) == 8 && length(segs[2]) == 4 && length(segs[3]) == 4 && length(segs[4]) == 4 && length(segs[5]) == 12) {
          return substr(wid, 1, RSTART - 1)
        }
      }
      if (match(wid, /-worker-[A-Za-z0-9_]+$/)) return substr(wid, 1, RSTART - 1)
      if (match(wid, /-[0-9a-f]+$/)) return substr(wid, 1, RSTART - 1)
      return ""
    }
    # {"timestamp":"2026-11-18T22:27:36.123456Z","level":"WARN","fields":{"message":"..."
    # journalctl without --quiet prints "-- No entries --" for an empty
    # window; skip that banner so an idle hub is not reported as "no JSON".
    /^-- / { next }
    {
      lines++
      if (!match($0, /"timestamp":"[0-9T:.-]+Z"/)) next
      events++
      if (substr($0, RSTART + 13, 19) < since) next
      seen++
    }
    # These three message strings are pinned to worker-slots-exporter.py by config_test.sh.
    /"message":"Worker timed out, removing from pool"/ {
      wh = (eph_enabled == "1") ? worker_id_host($0) : ""
      if (wh != "" && (wh in approved_eph)) spot_evicted++
      else evicted++
    }
    /"message":"Worker did not acknowledge a kill in time, removing from pool"/ { evicted++ }
    /"message":"Timing out operation"/ { timed_out++ }
    /"message":"Executing operation is not running on its worker; its result was lost, requeuing"/ { lost++ }
    /"message":"Worker no longer reports an operation it acknowledged and sent no result for; requeuing"/ { lost++ }
    END { printf "%d %d %d %d %d %d %d\n", lines, events, seen, evicted, spot_evicted, timed_out, lost }'
)
if [[ -s "$scratch/log-error" ]]; then
  die "could not read the hub's log: $(head -1 "$scratch/log-error")"
fi
# A log in another format would count as a quiet scheduler. Refuse it instead.
if ((raw_lines > 0 && log_events == 0)); then
  die "the hub's log has no JSON events; is NL_LOG=json set for the hub?"
fi

if ((forced_evictions > max_forced_evictions)); then
  problems+=("${forced_evictions} workers were evicted for being silent or for not acknowledging a kill in the last ${window_s}s (limit ${max_forced_evictions})")
fi
if ((operation_timeouts > max_operation_timeouts)); then
  problems+=("the scheduler timed out ${operation_timeouts} actions in the last ${window_s}s (limit ${max_operation_timeouts})")
fi
if ((lost_results > max_lost_results)); then
  problems+=("${lost_results} actions were queued again because their worker no longer had them in the last ${window_s}s (limit ${max_lost_results})")
fi

# ---------------------------------------------------------------------------
# Report.
# ---------------------------------------------------------------------------

facts="${workers}${expected_workers:+/${expected_workers}} workers, ${busy_slots} of ${total_slots} slots busy"
if ((spot_workers > 0)); then
  facts+=" (+${spot_workers} spot: ${spot_busy_slots} of ${spot_total_slots} slots busy)"
fi
facts+=", ${queued} queued"
if [[ "$queued" != "?" ]] && ((queued > 0)); then
  facts+=" (oldest ${oldest_queued_s}s"
  if ((schedulable == 0 && oldest_need > 1 && free_slots > 0)); then
    facts+=", waiting for ${oldest_need} CPUs"
  fi
  facts+=")"
fi
facts+="; last ${window_s}s: ${forced_evictions} forced evictions"
if ((spot_evictions > 0)); then
  facts+=" (${spot_evictions} spot silence evictions)"
fi
facts+=", ${operation_timeouts} operation timeouts, ${lost_results} lost results, ${log_lines} log lines"

if ((${#problems[@]} == 0)); then
  state=healthy
  line="healthy: ${facts}"
else
  state=unhealthy
  joined="$(printf '%s; ' "${problems[@]}")"
  line="UNHEALTHY: ${joined%; } | ${facts}"
fi
echo "$line"

previous="$(cat "$state_file" 2> /dev/null || echo healthy)"
if [[ "$state" != "$previous" ]]; then
  # A state that cannot be saved must not be lost quietly: the next run would
  # alert again, or never.
  echo "$state" > "$state_file" || die "could not write ${state_file}"
  if [[ -n "${NL_HEALTH_ALERT_CMD:-}" ]]; then
    NL_HEALTH_LINE="$line" NL_HEALTH_STATE="$state" sh -c "$NL_HEALTH_ALERT_CMD" ||
      echo "hub-health: warning: NL_HEALTH_ALERT_CMD failed" >&2
  fi
fi

[[ "$state" == healthy ]]
