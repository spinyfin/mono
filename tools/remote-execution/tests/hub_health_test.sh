#!/bin/bash
#
# Tests for nativelink/hub-health.sh, the check that tells a hub that is
# scheduling from one that is only running.
#
# The script is run as it runs on the hub, as a process, against a stub `curl`
# on PATH and a log file. The worker and queue listings and the log events are
# what a NativeLink 1.8.6 hub produced (admin API bodies and NL_LOG=json lines
# captured from one, with ids shortened); only the numbers and timestamps are
# varied here.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
health="${workspace}/tools/remote-execution/nativelink/hub-health.sh"
tmp="${TEST_TMPDIR:?}"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

# ---------------------------------------------------------------------------
# The hub, as the check sees it.
# ---------------------------------------------------------------------------

hub="${tmp}/hub"
mkdir -p "${hub}" "${tmp}/bin"

# curl: answers from the files in ${hub}. `<name>.code` is the HTTP status
# (000: nothing answered, and curl fails), `<name>.body` the body. Written
# with printf and not a here-document: the bash macOS ships puts those in a
# temporary file outside TMPDIR, which the test sandbox denies.
# shellcheck disable=SC2016  # the stub's own variables, expanded when it runs
printf '%s\n' \
  '#!/bin/bash' \
  'output=/dev/null' \
  'url=""' \
  'while [[ $# -gt 0 ]]; do' \
  '  case "$1" in' \
  '    --output) output="$2"; shift 2 ;;' \
  '    --max-time | --write-out) shift 2 ;;' \
  '    --silent) shift ;;' \
  '    *) url="$1"; shift ;;' \
  '  esac' \
  'done' \
  'name="${url##*/}"' \
  'echo "$url" >> "${HUB_FIXTURES}/requests"' \
  'code="$(cat "${HUB_FIXTURES}/${name}.code" 2> /dev/null || echo 200)"' \
  'printf "%s" "$code"' \
  'if [[ "$code" == "000" ]]; then' \
  '  exit 28' \
  'fi' \
  'cat "${HUB_FIXTURES}/${name}.body" > "$output" 2> /dev/null || true' \
  > "${tmp}/bin/curl"
chmod +x "${tmp}/bin/curl"
# journalctl: --quiet must be passed, or the empty-window banner would make
# an idle hub look like a non-JSON log. With --quiet, no entries is silence.
# shellcheck disable=SC2016
printf '%s\n' \
  '#!/bin/bash' \
  'echo "$*" >> "${HUB_FIXTURES}/journalctl-args"' \
  'quiet=0' \
  'while [[ $# -gt 0 ]]; do' \
  '  case "$1" in' \
  '    --quiet) quiet=1; shift ;;' \
  '    *) shift ;;' \
  '  esac' \
  'done' \
  'if [[ "$quiet" -ne 1 ]]; then' \
  '  echo "-- No entries --"' \
  '  exit 0' \
  'fi' \
  'if [[ -f "${HUB_FIXTURES}/journal.log" ]]; then' \
  '  cat "${HUB_FIXTURES}/journal.log"' \
  'fi' \
  > "${tmp}/bin/journalctl"
chmod +x "${tmp}/bin/journalctl"
export HUB_FIXTURES="${hub}"
export PATH="${tmp}/bin:${PATH}"

status_ok='[{"namespace":"/nativelink/stores/CAS_MAIN_STORE/FilesystemStore","status":{"Ok":{"struct_name":"nativelink_store::filesystem_store::FilesystemStore","message":"FilesystemStore::check_health: ok"}}}]'

# worker <name> <running> <max> <paused> <draining> [<available_cpus>]: one
# entry of the worker listing. available_cpus defaults to unused slots, which
# is what 1-CPU actions leave behind.
worker() {
  printf '{"id":"%s-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280","running_actions":%s,"max_inflight_tasks":%s,"is_paused":%s,"is_draining":%s,"last_update_timestamp":1795040758,"platform_properties":{"cpu_count":"%s","container-image":"","OSFamily":""},"available_platform_properties":{"container-image":"","OSFamily":"","cpu_count":"%s"},"free_memory_kb":null}' \
    "$1" "$2" "$3" "$4" "$5" "$3" "${6:-$(($3 - $2))}"
}

# set_workers <entry>...: the listing the hub answers with.
set_workers() {
  local IFS=,
  printf '[%s]' "$*" > "${hub}/workers.body"
}

# The check reads the real clock, so ages are relative to `now`, which
# reset_hub takes afresh for each case. Every age below is far from the limit
# it is compared with, and no assertion names an age to the second: a loaded
# machine can take seconds between writing a fixture and the check reading it.
now="$(date +%s)"

# set_queue <seconds queued>[:cpu_count]...: one queued action per argument.
# A bare age is an ordinary 1-CPU wait (empty platform_properties; the check
# defaults omitted cpu_count to 1). age:N is a queued N-CPU action.
set_queue() {
  local entries=() spec age cpu props
  for spec in "$@"; do
    age="${spec%%:*}"
    if [[ "$spec" == *:* ]]; then
      cpu="${spec#*:}"
      props="{\"cpu_count\":\"${cpu}\"}"
    else
      props="{}"
    fi
    entries+=("{\"operation_id\":\"52eeadfb-9b7e-4633-8bfb-4df45f3e3fd9\",\"queued_since_ms\":$(((now - age) * 1000)),\"priority\":0,\"platform_properties\":${props},\"client_last_seen_ms\":$((now * 1000))}")
  done
  local IFS=,
  printf '[%s]' "${entries[*]-}" > "${hub}/demand.body"
}

# stamp <seconds ago>: a log timestamp.
stamp() {
  local at=$((now - $1))
  date -u -d "@${at}" '+%Y-%m-%dT%H:%M:%S.000000Z' 2> /dev/null || date -u -r "${at}" '+%Y-%m-%dT%H:%M:%S.000000Z'
}

log="${tmp}/hub.log"

# event <seconds ago> <level> <message> [<more fields, as JSON members>]
event() {
  printf '{"timestamp":"%s","level":"%s","fields":{"message":"%s"%s},"target":"nativelink_scheduler"}\n' \
    "$(stamp "$1")" "$2" "$3" "${4:+,$4}" >> "$log"
}

timed_out() { event "$1" WARN "Worker timed out, removing from pool" '"worker_id":"probe1-1f1e39f0"'; }
kill_ignored() { event "$1" WARN "Worker did not acknowledge a kill in time, removing from pool" '"worker_id":"probe1-1f1e39f0","unacknowledged_kill_timeout_s":60'; }
# A worker that went away by itself, which is what a restart of it looks like.
left() { event "$1" INFO "Evicting worker from pool" '"worker_id":"probe1-1f1e39f0","is_disconnect":true,"running_actions":0,"reason":"Worker stream ended without going away"'; }
operation_timed_out() { event "$1" WARN "Timing out operation" '"operation_id":"0eae26f4","worker_id":"Some(probe1-1f1e39f0)"'; }
result_lost() { event "$1" WARN "Executing operation is not running on its worker; its result was lost, requeuing" '"operation_id":"0eae26f4"'; }
unreported() { event "$1" WARN "Worker no longer reports an operation it acknowledged and sent no result for; requeuing" '"operation_id":"0eae26f4"'; }

# A pool of six with nothing queued, a status page that answers, and a log
# with one ordinary line in it.
reset_hub() {
  now="$(date +%s)"
  rm -f "${hub}"/*.code "${hub}/requests" "${hub}/journalctl-args" "${hub}/journal.log" "${tmp}/health.state" "${tmp}/health.state.ephemeral-ids" "${tmp}/alerts"
  printf '%s' "$status_ok" > "${hub}/status.body"
  set_workers \
    "$(worker anaplian 3 10 false false)" "$(worker arbitrary 0 12 false false)" \
    "$(worker determinist 12 12 false false)" "$(worker rascal 1 12 false false)" \
    "$(worker skaffen 0 10 false false)" "$(worker zakalwe 2 10 false false)"
  set_queue
  : > "$log"
  event 30 INFO "Client connected" '"remote_addr":"127.0.0.1:58643"'
}

# The check keeps its scratch files under TMPDIR, as it does on the hub. In
# the test sandbox only the test's own directory is writable.
export TMPDIR="${tmp}"

# check [NAME=value]...: runs the check with the hub's settings and the given
# extra environment. Sets `line` to what it printed and `status` to its exit
# status.
check() {
  status=0
  line="$(env NL_HUB_ADMIN_LISTEN=127.0.0.1:50071 NL_HEALTH_EXPECTED_WORKERS=6 \
    NL_HEALTH_STATE_FILE="${tmp}/health.state" "$@" "$health" --log-file "$log" 2>&1)" || status=$?
}

# check_journal [NAME=value]...: the same, reading the log from the stub
# journalctl instead of a file.
check_journal() {
  status=0
  : > "${hub}/journalctl-args"
  line="$(env NL_HUB_ADMIN_LISTEN=127.0.0.1:50071 NL_HEALTH_EXPECTED_WORKERS=6 \
    NL_HEALTH_STATE_FILE="${tmp}/health.state" "$@" "$health" \
    --journal-unit nativelink-macos-hub.service 2>&1)" || status=$?
}

# expect <description> <exit status> <substring of the line>...
expect() {
  local description="$1" want_status="$2" part
  shift 2
  if [[ "$status" != "$want_status" ]]; then
    fail "${description}: expected exit ${want_status}, got ${status}: ${line}"
  fi
  for part in "$@"; do
    if [[ "$line" != *"$part"* ]]; then
      fail "${description}: expected '${part}' in: ${line}"
    fi
  done
}

# ---------------------------------------------------------------------------
# A hub that is scheduling.
# ---------------------------------------------------------------------------

reset_hub
check
expect "healthy" 0 "healthy: 6/6 workers, 18 of 66 slots busy, 0 queued" "0 forced evictions, 0 operation timeouts, 0 lost results"

# A busy pool is not an unhealthy one: actions wait, but every slot is taken.
reset_hub
set_workers "$(worker anaplian 10 10 false false)" "$(worker arbitrary 12 12 false false)" \
  "$(worker determinist 12 12 false false)" "$(worker rascal 12 12 false false)" \
  "$(worker skaffen 10 10 false false)" "$(worker zakalwe 10 10 false false)"
set_queue 900 700 20
check
expect "saturated" 0 "healthy:" "66 of 66 slots busy, 3 queued (oldest 9"

# One worker lost, and a worker restarted, in ten minutes is a day like any
# other.
reset_hub
timed_out 120
left 300
left 60
operation_timed_out 110
check
expect "one eviction" 0 "healthy:" "1 forced evictions, 1 operation timeouts"

# ---------------------------------------------------------------------------
# The loop of 2026-11-18: operations timed out, their workers evicted.
# ---------------------------------------------------------------------------

reset_hub
timed_out 400
kill_ignored 200
timed_out 20
check
expect "eviction loop" 1 "UNHEALTHY:" "3 workers were evicted for being silent or for not acknowledging a kill in the last 600s (limit 2)"

# The same three, but before the window.
reset_hub
timed_out 2000
kill_ignored 1500
timed_out 700
check
expect "evictions before the window" 0 "healthy:" "0 forced evictions"

reset_hub
for ago in 300 250 200 150 100; do operation_timed_out "$ago"; done
check
expect "operation timeouts" 1 "the scheduler timed out 5 actions in the last 600s (limit 4)"

reset_hub
for ago in 300 250 200; do result_lost "$ago"; done
for ago in 150 100; do unreported "$ago"; done
check
expect "lost results" 1 "5 actions were queued again because their worker no longer had them"

# The limits are the hub's to set.
reset_hub
timed_out 400
kill_ignored 200
timed_out 20
check NL_HEALTH_MAX_FORCED_EVICTIONS=3
expect "raised limit" 0 "healthy:" "3 forced evictions"
check NL_HEALTH_WINDOW_S=100
expect "shorter window" 0 "healthy:" "last 100s: 1 forced evictions"

# ---------------------------------------------------------------------------
# Workers that are gone, and a queue that does not move.
# ---------------------------------------------------------------------------

reset_hub
set_workers "$(worker anaplian 3 10 false false)" "$(worker arbitrary 0 12 false false)" \
  "$(worker rascal 1 12 false false)" "$(worker skaffen 0 10 false false)"
check
expect "two workers missing" 1 "UNHEALTHY: 4 of 6 workers are connected" "4/6 workers"
# With no expected count only an empty pool is a fault.
check NL_HEALTH_EXPECTED_WORKERS=
expect "no expected count" 0 "healthy: 4 workers"

reset_hub
set_workers
check
expect "no workers" 1 "UNHEALTHY: no worker is connected" "0/6 workers, 0 of 0 slots busy"

# Actions waiting for minutes while slots are free: nothing a client can see
# distinguishes this from a long build.
reset_hub
set_queue 400 30
check
expect "stuck queue" 1 "2 actions are queued, the oldest for 4" "s, while 48 slots are free (limit 300s)"
# A slot on a paused or draining worker is not one the scheduler may use.
reset_hub
set_workers "$(worker anaplian 10 10 false false)" "$(worker arbitrary 0 12 true false)" \
  "$(worker determinist 12 12 false false)" "$(worker rascal 0 12 false true)" \
  "$(worker skaffen 10 10 false false)" "$(worker zakalwe 10 10 false false)"
set_queue 400
check
expect "free slots only on paused and draining workers" 0 "healthy:" "42 of 66 slots busy, 1 queued (oldest 4"
# Just queued is not stuck.
reset_hub
set_queue 30
check
expect "fresh queue" 0 "healthy:" "1 queued (oldest "

# A 4-CPU action occupies four CPUs and one running_actions slot. Unused
# inflight slots are not capacity the scheduler can use.
reset_hub
set_workers \
  "$(worker anaplian 1 4 false false 0)" "$(worker arbitrary 1 4 false false 0)" \
  "$(worker determinist 1 4 false false 0)" "$(worker rascal 1 4 false false 0)" \
  "$(worker skaffen 1 4 false false 0)" "$(worker zakalwe 1 4 false false 0)"
set_queue 400
check
expect "worker filled by a 4-CPU action" 0 "healthy:" "6 of 24 slots busy, 1 queued (oldest 4"

# A 4-CPU action waiting beside 1-3 free CPUs is waiting for CPUs, not a
# stuck scheduler. Restarting the hub would throw away that wait.
reset_hub
set_workers \
  "$(worker anaplian 1 4 false false 3)" "$(worker arbitrary 1 4 false false 3)" \
  "$(worker determinist 1 4 false false 3)" "$(worker rascal 1 4 false false 3)" \
  "$(worker skaffen 1 4 false false 3)" "$(worker zakalwe 1 4 false false 3)"
set_queue 400:4
check
expect "queued 4-CPU action with fewer than 4 CPUs free" 0 "healthy:" "waiting for 4 CPUs"
if [[ "$line" == *"slots are free"* ]]; then
  fail "queued 4-CPU action with fewer than 4 CPUs free: reported as stuck: ${line}"
fi
# The same wait is stuck when a worker actually has 4 free CPUs.
reset_hub
set_workers \
  "$(worker anaplian 0 4 false false 4)" "$(worker arbitrary 4 4 false false 0)" \
  "$(worker determinist 4 4 false false 0)" "$(worker rascal 4 4 false false 0)" \
  "$(worker skaffen 4 4 false false 0)" "$(worker zakalwe 4 4 false false 0)"
set_queue 400:4
check
expect "queued 4-CPU action with a free 4-CPU worker" 1 "1 actions are queued, the oldest for 4" "s, while 4 slots are free (limit 300s)"

# ---------------------------------------------------------------------------
# A hub that does not answer, or says a store has failed.
# ---------------------------------------------------------------------------

reset_hub
echo 000 > "${hub}/status.code"
check
expect "no answer" 1 "UNHEALTHY: the hub did not answer a status request within 10s" "?/6 workers"
if grep -q admin "${hub}/requests"; then
  fail "no answer: the admin API was asked after the status page did not answer"
fi

reset_hub
echo 503 > "${hub}/status.code"
check
expect "failed store" 1 "the hub reports a failed or stalled store (its status page answers 503)" "6/6 workers"

reset_hub
echo 404 > "${hub}/workers.code"
check
expect "no admin API" 1 "the hub's admin API did not answer (workers: HTTP 404, queue: HTTP 200)"

# ---------------------------------------------------------------------------
# The check must not report a scheduler it cannot see as a quiet one.
# ---------------------------------------------------------------------------

reset_hub
printf '  2026-11-18T22:27:58.269004Z  WARN nativelink_scheduler: Worker timed out, removing from pool, worker_id: probe1\n' > "$log"
check
expect "log in another format" 2 "the hub's log has no JSON events"

reset_hub
printf '%s\n' '-- No entries --' > "$log"
check
expect "empty-window banner in a log file" 0 "healthy: 6/6 workers"

reset_hub
check_journal
expect "idle journal" 0 "healthy: 6/6 workers"
if ! grep -q -- '--quiet' "${hub}/journalctl-args"; then
  fail "idle journal: journalctl was not passed --quiet: $(cat "${hub}/journalctl-args")"
fi
# The hub is a system unit: its journal is read without --user.
if grep -q -- '--user' "${hub}/journalctl-args"; then
  fail "idle journal: journalctl was passed --user, but the hub is a system unit: $(cat "${hub}/journalctl-args")"
fi
cp "$log" "${hub}/journal.log"
check_journal
expect "journal with JSON" 0 "healthy: 6/6 workers" "1 log lines"

reset_hub
status=0
line="$(env NL_HUB_ADMIN_LISTEN=127.0.0.1:50071 NL_HEALTH_STATE_FILE="${tmp}/health.state" \
  "$health" --log-file "${tmp}/no-such-log" 2>&1)" || status=$?
expect "missing log" 2 "could not read the hub's log"

reset_hub
: > "${tmp}/alerts"
alert="printf '%s|%s\n' \"\$NL_HEALTH_STATE\" \"\$NL_HEALTH_LINE\" >> '${tmp}/alerts'"
status=0
line="$(env NL_HUB_ADMIN_LISTEN=127.0.0.1:50071 NL_HEALTH_STATE_FILE="${tmp}/health.state" \
  NL_HEALTH_ALERT_CMD="$alert" "$health" --log-file "${tmp}/no-such-log" 2>&1)" || status=$?
expect "missing log alerts" 2 "could not read the hub's log"
if ! grep -q '^error|hub-health: error: could not read the hub' "${tmp}/alerts"; then
  fail "missing log: expected an error alert, got: $(cat "${tmp}/alerts" 2>/dev/null)"
fi

status=0
line="$(env -u NL_HUB_ADMIN_LISTEN "$health" --log-file "$log" 2>&1)" || status=$?
expect "no admin address" 2 "NL_HUB_ADMIN_LISTEN is not set"

# A configuration error alerts once: state_file is set before validation, so
# a missing NL_HUB_ADMIN_LISTEN does not fire the hook every minute.
: > "${tmp}/alerts"
alert="printf '%s|%s\n' \"\$NL_HEALTH_STATE\" \"\$NL_HEALTH_LINE\" >> '${tmp}/alerts'"
rm -f "${tmp}/health.state"
status=0
line="$(env -u NL_HUB_ADMIN_LISTEN NL_HEALTH_STATE_FILE="${tmp}/health.state" \
  NL_HEALTH_ALERT_CMD="$alert" "$health" --log-file "$log" 2>&1)" || status=$?
expect "no admin address alerts" 2 "NL_HUB_ADMIN_LISTEN is not set"
if ! grep -q '^error|hub-health: error: NL_HUB_ADMIN_LISTEN is not set' "${tmp}/alerts"; then
  fail "no admin address: expected an error alert, got: $(cat "${tmp}/alerts" 2>/dev/null)"
fi
status=0
line="$(env -u NL_HUB_ADMIN_LISTEN NL_HEALTH_STATE_FILE="${tmp}/health.state" \
  NL_HEALTH_ALERT_CMD="$alert" "$health" --log-file "$log" 2>&1)" || status=$?
expect "no admin address alerts again" 2 "NL_HUB_ADMIN_LISTEN is not set"
if [[ "$(wc -l < "${tmp}/alerts" | tr -d ' ')" != "1" ]]; then
  fail "no admin address: expected one alert for two runs, got: $(cat "${tmp}/alerts")"
fi

status=0
line="$(env NL_HUB_ADMIN_LISTEN=127.0.0.1:50071 "$health" 2>&1)" || status=$?
expect "no log source" 2 "one of --journal-unit or --log-file is required"

reset_hub
check NL_HEALTH_MAX_QUEUE_AGE_S=soon
expect "a limit that is not a number" 2 "a limit is not a whole number"

# ---------------------------------------------------------------------------
# The alert runs when the state changes, and only then.
# ---------------------------------------------------------------------------

reset_hub
alert="printf '%s|%s\n' \"\$NL_HEALTH_STATE\" \"\$NL_HEALTH_LINE\" >> '${tmp}/alerts'"
check NL_HEALTH_ALERT_CMD="$alert"
expect "alert: healthy from the start" 0 "healthy:"
if [[ -e "${tmp}/alerts" ]]; then
  fail "alert: ran for a hub that was healthy from the first run: $(cat "${tmp}/alerts")"
fi
set_workers
check NL_HEALTH_ALERT_CMD="$alert"
check NL_HEALTH_ALERT_CMD="$alert"
expect "alert: still unhealthy" 1 "no worker is connected"
if [[ "$(wc -l < "${tmp}/alerts" | tr -d ' ')" != "1" ]]; then
  fail "alert: expected one alert for two unhealthy runs, got: $(cat "${tmp}/alerts")"
fi
if ! grep -q '^unhealthy|UNHEALTHY: no worker is connected' "${tmp}/alerts"; then
  fail "alert: the alert does not carry the state and the line: $(cat "${tmp}/alerts")"
fi
set_workers "$(worker anaplian 0 10 false false)" "$(worker arbitrary 0 12 false false)" \
  "$(worker determinist 0 12 false false)" "$(worker rascal 0 12 false false)" \
  "$(worker skaffen 0 10 false false)" "$(worker zakalwe 0 10 false false)"
check NL_HEALTH_ALERT_CMD="$alert"
expect "alert: recovered" 0 "healthy:"
if [[ "$(wc -l < "${tmp}/alerts" | tr -d ' ')" != "2" ]] || ! grep -q '^healthy|healthy: 6/6 workers' "${tmp}/alerts"; then
  fail "alert: expected a second alert on recovery, got: $(cat "${tmp}/alerts")"
fi
# An alert command that fails does not change the verdict.
set_workers
check NL_HEALTH_ALERT_CMD="exit 3"
expect "alert: failing command" 1 "no worker is connected"

# ---------------------------------------------------------------------------
# Ephemeral Spot workers: static fleet derived from release/hosts.json,
# optional arrivals, scale-in, silence evictions, masked static loss,
# stuck-queue isolation, strict identity/tier validation, and rollback switch.
# ---------------------------------------------------------------------------

hosts_json="${workspace}/tools/remote-execution/nativelink/release/hosts.json"
static_csv="$(python3 -c 'import json,sys; print(",".join(sorted(h["name"] for h in json.load(open(sys.argv[1]))["hosts"])))' "$hosts_json")"
static_count="$(python3 -c 'import json,sys; print(len(json.load(open(sys.argv[1]))["hosts"]))' "$hosts_json")"
static_total_slots="$(python3 -c 'import json,sys; print(sum(h["slots"] for h in json.load(open(sys.argv[1]))["hosts"]))' "$hosts_json")"
ephemeral_csv="$(python3 -c 'import json,sys; print(",".join(sorted(h["name"] for h in json.load(open(sys.argv[1])).get("ephemeral_hosts", []))))' "$hosts_json")"
ephemeral_specs_csv="$(python3 -c 'import json,sys; hs=sorted(json.load(open(sys.argv[1])).get("ephemeral_hosts", []), key=lambda h: h["name"]); print(",".join(":".join(str(x) for x in ([h["name"], h["platform"], h["slots"]] if "slots" in h else [h["name"], h["platform"]])) for h in hs))' "$hosts_json")"
horza_slots="$(python3 -c 'import json,sys; print(next(h["slots"] for h in json.load(open(sys.argv[1])).get("ephemeral_hosts", []) if h["name"] == "horza"))' "$hosts_json")"

write_fleet_fixture() {
  python3 -c '
import json, sys

hosts_path, out_path, mode = sys.argv[1], sys.argv[2], sys.argv[3]
hosts_doc = json.load(open(hosts_path))
fleet = hosts_doc["hosts"]
ephemeral_by_name = {h["name"]: h for h in hosts_doc.get("ephemeral_hosts", [])}

def row(name, osf, slots, running=0, tier=None, wid=None, include_host=True, paused=False, draining=False):
    props = {"cpu_count": str(slots), "OSFamily": osf}
    if include_host:
        props["worker-host"] = name
    if tier is not None:
        props["worker_tier"] = tier
    return {
        "id": wid if wid is not None else f"{name}-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280",
        "running_actions": running,
        "max_inflight_tasks": slots,
        "is_paused": paused,
        "is_draining": draining,
        "platform_properties": props,
        "available_platform_properties": {"cpu_count": str(max(0, slots - running)), "OSFamily": osf},
    }

approved_case = mode.startswith("approved-") or mode.startswith("missing-approved-")
rows = []
for idx, h in enumerate(fleet):
    if (mode.startswith("missing-empiricist") or mode.startswith("missing-approved-")) \
        and h["name"] == "empiricist":
        continue
    osf = "macos" if h["platform"].startswith("darwin") else "linux"
    tier = "local" if approved_case else (
        None if mode == "legacy-static" else ("local" if idx % 2 == 0 else None)
    )
    if mode == "static-mislabelled-spot" and h["name"] == "empiricist":
        tier = "spot"
    busy = h["slots"] if mode.startswith("saturated-static") else 0
    rows.append(row(h["name"], osf, h["slots"], running=busy, tier=tier))

if mode in ("approved-horza", "missing-approved-horza"):
    rows.append(row("horza", "linux", ephemeral_by_name["horza"]["slots"], running=3, tier="spot"))
elif mode == "approved-balveda":
    rows.append(row("balveda", "linux", 8, running=3, tier="spot"))
elif mode in ("plus-two-spot", "missing-empiricist-two-spot"):
    rows.append(row("az-spot-1", "linux", 16, running=3, tier="spot"))
    rows.append(row("az-spot-2", "linux", 16, running=2, tier="spot", draining=True))
elif mode in ("plus-one-spot", "missing-empiricist-one-spot"):
    rows.append(row("az-spot-1", "linux", 16, running=3, tier="spot"))
elif mode in ("saturated-static-with-idle-spot",):
    rows.append(row("az-spot-1", "linux", 16, running=0, tier="spot"))
elif mode == "unapproved-prefix-spot":
    rows.append(row("az-spot-3", "linux", 16, running=0, tier="spot"))
elif mode == "spot-missing-tier":
    rows.append(row("az-spot-1", "linux", 16, running=0, tier=None))
elif mode == "spot-local-tier":
    rows.append(row("az-spot-1", "linux", 16, running=0, tier="local"))
elif mode == "unknown-legacy-worker":
    rows.append(row("mystery-host", "linux", 8, running=0, tier=None))
elif mode == "duplicate-spot":
    rows.append(row("az-spot-1", "linux", 16, running=1, tier="spot", wid="az-spot-1-11111111-5c8d-6b6c-929e-f6eb2520d280"))
    rows.append(row("az-spot-1", "linux", 16, running=1, tier="spot", wid="az-spot-1-22222222-5c8d-6b6c-929e-f6eb2520d280"))
elif mode == "mismatched-spot-id":
    rows.append(row("az-spot-1", "linux", 16, running=0, tier="spot", wid="rogue-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"))
elif mode == "spot-wrong-os":
    rows.append(row("az-spot-1", "macos", 16, running=0, tier="spot"))
elif mode == "spot-slot-drift":
    rows.append(row("az-spot-1", "linux", 8, running=0, tier="spot"))

json.dump(rows, open(out_path, "w"))
' "$hosts_json" "${hub}/workers.body" "$1"
}

check_ephemeral() {
  status=0
  line="$(env NL_HUB_ADMIN_LISTEN=127.0.0.1:50071 \
    NL_HEALTH_EXPECTED_WORKERS="$static_count" \
    NL_HEALTH_STATIC_WORKERS="$static_csv" \
    NL_HEALTH_EPHEMERAL_WORKERS="az-spot-1,az-spot-2" \
    NL_HEALTH_STATE_FILE="${tmp}/health.state" "$@" "$health" --log-file "$log" 2>&1)" || status=$?
}

# 1. Full static fleet alone (older static payloads without worker_tier, and derived expected count).
reset_hub
write_fleet_fixture legacy-static
status=0
line="$(env NL_HUB_ADMIN_LISTEN=127.0.0.1:50071 \
  NL_HEALTH_STATIC_WORKERS="$static_csv" \
  NL_HEALTH_EPHEMERAL_WORKERS="az-spot-1,az-spot-2" \
  NL_HEALTH_STATE_FILE="${tmp}/health.state" "$health" --log-file "$log" 2>&1)" || status=$?
expect "static fleet alone (derived expected count)" 0 \
  "healthy: ${static_count}/${static_count} workers, 0 of ${static_total_slots} slots busy, 0 queued"

# 2. Full static fleet + 2 optional Spot workers, then scale-in to 1 and 0.
reset_hub
write_fleet_fixture plus-two-spot
check_ephemeral
expect "static fleet plus two spot workers" 0 \
  "healthy: ${static_count}/${static_count} workers, 0 of ${static_total_slots} slots busy (+2 spot: 5 of 32 slots busy), 0 queued"

reset_hub
write_fleet_fixture plus-one-spot
check_ephemeral
expect "spot scale-in to one worker" 0 \
  "healthy: ${static_count}/${static_count} workers, 0 of ${static_total_slots} slots busy (+1 spot: 3 of 16 slots busy), 0 queued"

# Record validated Spot IDs while they are connected, then scale in to zero
# and evict those exact IDs (keep the ids file; prefix-only matching is not enough).
reset_hub
write_fleet_fixture plus-two-spot
check_ephemeral
: > "$log"
write_fleet_fixture legacy-static
event 300 WARN "Worker timed out, removing from pool" '"worker_id":"az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"'
event 180 WARN "Worker timed out, removing from pool" '"worker_id":"az-spot-2-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"'
event 60 WARN "Worker timed out, removing from pool" '"worker_id":"az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"'
check_ephemeral
expect "spot scale-in to zero after three spot silence evictions" 0 \
  "healthy: ${static_count}/${static_count} workers" "0 forced evictions (3 spot silence evictions)"

# Approved-name workers that were never validated (missing tier) stay on the
# primary eviction counter after they leave the listing.
reset_hub
write_fleet_fixture spot-missing-tier
check_ephemeral
: > "$log"
write_fleet_fixture legacy-static
event 300 WARN "Worker timed out, removing from pool" '"worker_id":"az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"'
event 180 WARN "Worker timed out, removing from pool" '"worker_id":"az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"'
event 60 WARN "Worker timed out, removing from pool" '"worker_id":"az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"'
check_ephemeral
expect "unvalidated approved-name silence evictions stay on the primary counter" 1 \
  "UNHEALTHY: 3 workers were evicted"

# Kill-ack evictions on Spot are unexpected faults and still count toward forced_evictions.
reset_hub
write_fleet_fixture plus-one-spot
event 300 WARN "Worker did not acknowledge a kill in time, removing from pool" '"worker_id":"az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280","unacknowledged_kill_timeout_s":60'
event 180 WARN "Worker did not acknowledge a kill in time, removing from pool" '"worker_id":"az-spot-1-2f1e39f0-5c8d-6b6c-929e-f6eb2520d280","unacknowledged_kill_timeout_s":60'
event 60 WARN "Worker did not acknowledge a kill in time, removing from pool" '"worker_id":"az-spot-1-3f1e39f0-5c8d-6b6c-929e-f6eb2520d280","unacknowledged_kill_timeout_s":60'
check_ephemeral
expect "spot kill-ack evictions remain unhealthy" 1 \
  "UNHEALTHY: 3 workers were evicted for being silent or for not acknowledging a kill"

# Silence evictions of an unapproved az-spot-* prefix still count as forced evictions.
reset_hub
write_fleet_fixture legacy-static
event 300 WARN "Worker timed out, removing from pool" '"worker_id":"az-spot-9-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280"'
event 180 WARN "Worker timed out, removing from pool" '"worker_id":"az-spot-9-2f1e39f0-5c8d-6b6c-929e-f6eb2520d280"'
event 60 WARN "Worker timed out, removing from pool" '"worker_id":"az-spot-9-3f1e39f0-5c8d-6b6c-929e-f6eb2520d280"'
check_ephemeral
expect "unapproved spot prefix silence evictions are not ignored" 1 \
  "UNHEALTHY: 3 workers were evicted"

# 3. Loss of a static worker while Spot keeps total worker count >= expected static count.
missing_static_count=$((static_count - 1))
reset_hub
write_fleet_fixture missing-empiricist-one-spot
check_ephemeral
expect "missing static worker not masked by one spot worker" 1 \
  "UNHEALTHY: ${missing_static_count} of ${static_count} workers are connected (missing: empiricist)" \
  "${missing_static_count}/${static_count} workers" "(+1 spot:"

reset_hub
write_fleet_fixture missing-empiricist-two-spot
check_ephemeral
expect "missing static worker not masked by two spot workers" 1 \
  "UNHEALTHY: ${missing_static_count} of ${static_count} workers are connected (missing: empiricist)" \
  "${missing_static_count}/${static_count} workers" "(+2 spot:"

# The production hosts.json approves horza only. Its optional Spot capacity must
# not change the required count, and an unapproved Spot VM must still fail closed.
reset_hub
write_fleet_fixture approved-horza
check_ephemeral \
  NL_HEALTH_EPHEMERAL_WORKERS="$ephemeral_csv" \
  NL_HEALTH_EPHEMERAL_SPECS="$ephemeral_specs_csv"
expect "real hosts.json: static workers plus horza are healthy" 0 \
  "healthy: ${static_count}/${static_count} workers, 0 of ${static_total_slots} slots busy (+1 spot: 3 of ${horza_slots} slots busy), 0 queued"

# Reconnecting with the new capacity before rolling out hub.env is unhealthy.
check_ephemeral \
  NL_HEALTH_EPHEMERAL_WORKERS="$ephemeral_csv" \
  NL_HEALTH_EPHEMERAL_SPECS="horza:linux-x86_64:16"
expect "old hub expectations reject horza's reduced capacity" 1 \
  "UNHEALTHY:" "Slot drift on ephemeral worker horza"

reset_hub
write_fleet_fixture approved-none
: > "${tmp}/alerts"
alert="printf '%s|%s\\n' \"\$NL_HEALTH_STATE\" \"\$NL_HEALTH_LINE\" >> '${tmp}/alerts'"
check_ephemeral \
  NL_HEALTH_EPHEMERAL_WORKERS="$ephemeral_csv" \
  NL_HEALTH_EPHEMERAL_SPECS="$ephemeral_specs_csv" \
  NL_HEALTH_ALERT_CMD="$alert"
expect "real hosts.json: horza absent stays healthy" 0 \
  "healthy: ${static_count}/${static_count} workers, 0 of ${static_total_slots} slots busy, 0 queued"
if [[ -s "${tmp}/alerts" ]]; then
  fail "horza absent: a configured-but-offline Spot worker must not alert: $(cat "${tmp}/alerts")"
fi

reset_hub
write_fleet_fixture missing-approved-horza
check_ephemeral \
  NL_HEALTH_EPHEMERAL_WORKERS="$ephemeral_csv" \
  NL_HEALTH_EPHEMERAL_SPECS="$ephemeral_specs_csv"
expect "real hosts.json: missing static worker plus horza is unhealthy" 1 \
  "UNHEALTHY: ${missing_static_count} of ${static_count} workers are connected (missing: empiricist)" \
  "${missing_static_count}/${static_count} workers" "(+1 spot:"

reset_hub
write_fleet_fixture approved-balveda
check_ephemeral \
  NL_HEALTH_EPHEMERAL_WORKERS="$ephemeral_csv" \
  NL_HEALTH_EPHEMERAL_SPECS="$ephemeral_specs_csv"
expect "real hosts.json: unlisted Spot worker stays unexpected" 1 \
  "UNHEALTHY:" "unapproved spot worker connected: balveda"

# 4. Stuck-queue isolation: idle test-only Spot capacity does not false-fail a queued
#    local_only=1 compile action, while a queued spot-eligible Linux test still trips.
reset_hub
write_fleet_fixture saturated-static-with-idle-spot
printf '[{"operation_id":"op-compile","queued_since_ms":%s,"priority":0,"platform_properties":{"OSFamily":"linux","cpu_count":"1","local_only":"1"},"client_last_seen_ms":%s}]' \
  "$(((now - 400) * 1000))" "$((now * 1000))" > "${hub}/demand.body"
check_ephemeral
expect "queued local_only compile with only spot slots free stays healthy" 0 \
  "healthy: ${static_count}/${static_count} workers" "(+1 spot: 0 of 16 slots busy), 1 queued"

printf '[{"operation_id":"op-test","queued_since_ms":%s,"priority":0,"platform_properties":{"OSFamily":"linux","cpu_count":"1"},"client_last_seen_ms":%s}]' \
  "$(((now - 400) * 1000))" "$((now * 1000))" > "${hub}/demand.body"
check_ephemeral
expect "queued spot-eligible test with free spot slots trips stuck queue" 1 \
  "UNHEALTHY: 1 actions are queued, the oldest for 4" "while 16 slots are free"

printf '[{"operation_id":"op-test0","queued_since_ms":%s,"priority":0,"platform_properties":{"OSFamily":"linux","cpu_count":"1","local_only":"0"},"client_last_seen_ms":%s}]' \
  "$(((now - 400) * 1000))" "$((now * 1000))" > "${hub}/demand.body"
check_ephemeral
expect "queued local_only=0 test still uses spot slots" 1 \
  "UNHEALTHY: 1 actions are queued, the oldest for 4" "while 16 slots are free"

printf '[{"operation_id":"op-test-false","queued_since_ms":%s,"priority":0,"platform_properties":{"OSFamily":"linux","cpu_count":"1","local_only":"false"},"client_last_seen_ms":%s}]' \
  "$(((now - 400) * 1000))" "$((now * 1000))" > "${hub}/demand.body"
check_ephemeral
expect "queued local_only=false test still uses spot slots" 1 \
  "UNHEALTHY: 1 actions are queued, the oldest for 4" "while 16 slots are free"

# 5. Strict validation of unapproved, tier-mismatched, unknown, and duplicate registrations.
for case_spec in \
  "unapproved-prefix-spot|unapproved spot worker connected: az-spot-3" \
  "spot-missing-tier|invalid worker_tier None" \
  "spot-local-tier|invalid worker_tier 'local'" \
  "static-mislabelled-spot|Static worker empiricist has mismatched worker_tier 'spot'" \
  "unknown-legacy-worker|unexpected worker connected: mystery-host" \
  "duplicate-spot|Duplicate ephemeral worker registration: az-spot-1" \
  "mismatched-spot-id|mismatched worker id"
do
  fixture_mode="${case_spec%%|*}"
  want_msg="${case_spec#*|}"
  reset_hub
  write_fleet_fixture "$fixture_mode"
  check_ephemeral
  expect "reject ${fixture_mode}" 1 "UNHEALTHY:" "$want_msg"
done

# 6. Runtime rollback switch NL_HEALTH_EPHEMERAL_WORKERS_ENABLED=0 restores prior counting.
reset_hub
write_fleet_fixture plus-one-spot
check_ephemeral NL_HEALTH_EPHEMERAL_WORKERS_ENABLED=0
plus_one_total=$((static_count + 1))
expect "rollback switch restores total worker count" 0 \
  "healthy: ${plus_one_total}/${static_count} workers"

# Configuration errors fail closed with exit status 2.
reset_hub
write_fleet_fixture legacy-static
check_ephemeral NL_HEALTH_EPHEMERAL_WORKERS="empiricist"
expect "overlapping static and ephemeral config fails closed" 2 "overlap"
check_ephemeral NL_HEALTH_STATIC_WORKERS="" NL_HEALTH_EXPECTED_WORKERS=""
expect "ephemeral list without static list fails closed" 2 "requires a non-empty NL_HEALTH_STATIC_WORKERS"
check_ephemeral NL_HEALTH_EPHEMERAL_WORKERS_ENABLED="maybe"
expect "invalid rollback switch fails closed" 2 "NL_HEALTH_EPHEMERAL_WORKERS_ENABLED must be 0 or 1"

# Wrong OSFamily / slot drift via hub.env-rendered NL_HEALTH_EPHEMERAL_SPECS.
reset_hub
write_fleet_fixture spot-wrong-os
check_ephemeral NL_HEALTH_EPHEMERAL_SPECS="az-spot-1:linux-x86_64:16,az-spot-2:linux-x86_64:16"
expect "wrong OSFamily spot worker via NL_HEALTH_EPHEMERAL_SPECS fails closed" 1 "mismatched OSFamily"
reset_hub
write_fleet_fixture spot-slot-drift
check_ephemeral NL_HEALTH_EPHEMERAL_SPECS="az-spot-1:linux-x86_64:16,az-spot-2:linux-x86_64:16"
expect "slot-drift spot worker via NL_HEALTH_EPHEMERAL_SPECS fails closed" 1 "Slot drift on ephemeral worker az-spot-1"
reset_hub
write_fleet_fixture legacy-static
check_ephemeral NL_HEALTH_EPHEMERAL_SPECS="az-spot-1:bad-platform:16"
expect "invalid NL_HEALTH_EPHEMERAL_SPECS fails closed" 1 "invalid static/ephemeral worker configuration"

add_unapproved_spot() {
  python3 -c '
import json, sys
path = sys.argv[1]
rows = json.load(open(path))
rows.append({
    "id": "az-spot-1-1f1e39f0-5c8d-6b6c-929e-f6eb2520d280",
    "running_actions": 0,
    "max_inflight_tasks": 16,
    "is_paused": False,
    "is_draining": False,
    "platform_properties": {
        "cpu_count": "16",
        "OSFamily": "linux",
        "worker-host": "az-spot-1",
        "worker_tier": "spot",
    },
    "available_platform_properties": {"cpu_count": "16", "OSFamily": "linux"},
})
json.dump(rows, open(path, "w"))
' "${hub}/workers.body"
}

# With no ephemeral identities configured, elastic handling stays inert: the
# prior aggregate path counts any connected worker and does not reject an
# unapproved worker_tier. Production renders no identity lists; a static-only
# list must not enable the new classification either.
for case_name in unconfigured static-only; do
  reset_hub
  write_fleet_fixture legacy-static
  add_unapproved_spot
  status=0
  if [[ "$case_name" == static-only ]]; then
    line="$(env NL_HUB_ADMIN_LISTEN=127.0.0.1:50071 \
      NL_HEALTH_EXPECTED_WORKERS="$static_count" \
      NL_HEALTH_STATIC_WORKERS="$static_csv" \
      NL_HEALTH_STATE_FILE="${tmp}/health.state" "$health" --log-file "$log" 2>&1)" || status=$?
  else
    line="$(env NL_HUB_ADMIN_LISTEN=127.0.0.1:50071 \
      NL_HEALTH_EXPECTED_WORKERS="$static_count" \
      NL_HEALTH_STATE_FILE="${tmp}/health.state" "$health" --log-file "$log" 2>&1)" || status=$?
  fi
  expect "$case_name elastic handling stays inert" 0 \
    "healthy: $((static_count + 1))/${static_count} workers"
done

if [[ "$failures" -ne 0 ]]; then
  echo "${failures} assertion(s) failed" >&2
  exit 1
fi
echo "ok"
