#!/bin/bash
#
# Pins what the remote-execution files promise each other.
#
# None of these files is exercised by a build: they are installed on the hub
# and the workers by hand. A value changed in one of them and not in the file
# that depends on it still looks fine in review and fails on the host, or
# worse, does not fail: a scheduler ceiling below what a worker may spend on
# one action ends work that would have finished.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
dir="${workspace}/tools/remote-execution"
hub="${dir}/nativelink/hub.json5"
worker="${dir}/nativelink/worker-macos.json5"
linux_worker="${dir}/nativelink/headcrash-worker/worker.json5"
plist="${dir}/nativelink/com.brianduff.nativelink.plist"
hub_unit="${dir}/nativelink/nativelink-macos-hub.service"
health_unit="${dir}/nativelink/nativelink-macos-hub-health.service"
health_timer="${dir}/nativelink/nativelink-macos-hub-health.timer"
health="${dir}/nativelink/hub-health.sh"
textfile="${dir}/nativelink/hub-textfile-metrics.sh"
textfile_unit="${dir}/nativelink/nativelink-hub-textfile.service"
textfile_timer="${dir}/nativelink/nativelink-hub-textfile.timer"
slots_exporter="${dir}/nativelink/worker-slots-exporter.py"
slots_unit="${dir}/nativelink/nativelink-worker-slots-exporter.service"
build="${dir}/nativelink/build-worker.sh"
readme="${dir}/README.md"
dev_watchdog="${dir}/dev-remote-workspace-status.sh"
remote_status="${dir}/remote-status.sh"
grafana_overview="${dir}/grafana/dashboards/nativelink-overview.json"
grafana_alerts="${dir}/grafana/alerting/nativelink-hub.yaml"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

# Retired patches must never silently become unused build inputs again.
# BUILD.bazel includes reintroduced patches and retired-directory files in runfiles.
python3 -c '
import pathlib, sys
root = pathlib.Path(sys.argv[1])
if (root / "patches").exists():
    sys.exit("The retired NativeLink patches directory must remain absent")
patches = list(root.rglob("*.patch"))
if patches:
    sys.exit("Change the NativeLink fork instead of adding patches: " + str(patches))
' "${dir}/nativelink" || fail "retired NativeLink patches must remain absent"

# Prints the lines of a JSON5 file that are not comments, without indentation.
settings() {
  grep -v -E '^[[:space:]]*//' "$1" | sed -E 's/^[[:space:]]+//'
}

# setting <file> <key>: the number a `key: <number>,` line of the file sets.
# Fails the test if the file does not set it exactly once.
setting() {
  local values
  values="$(settings "$1" | sed -n -E "s/^$2: ([0-9]+),\$/\1/p")"
  if [[ ! "$values" =~ ^[0-9]+$ ]]; then
    fail "$(basename "$1") must set $2 exactly once, to a number (found: '${values}')"
    echo 0
    return
  fi
  echo "$values"
}

# ---------------------------------------------------------------------------
# The scheduler's timeouts: all written out, and each the value the runbook's
# table gives a reason for.
# ---------------------------------------------------------------------------

expect_setting() {
  local actual
  actual="$(setting "$1" "$2")"
  if [[ "$actual" != "$3" ]]; then
    fail "$(basename "$1"): $2 is ${actual}, expected $3. If the change is meant, change the reason next to it, README.md's table and this test together."
  fi
  # The runbook's table has a row for it with the same value.
  if ! grep -q -E "^\| \`$2\` +\| $3 " "$readme"; then
    fail "README.md's \"Timeouts\" table has no row giving $2 as $3"
  fi
}

# Checks that a numeric setting is set in the config and matches the value
# documented in README.md's "Timeouts" table, without mirroring a literal copy.
expect_documented_setting() {
  local actual
  actual="$(setting "$1" "$2")"
  if [[ "$actual" == "0" ]]; then
    return
  fi
  if ! grep -q -E "^\| \`$2\` +\| ${actual} " "$readme"; then
    fail "README.md's \"Timeouts\" table has no row giving $2 as ${actual}"
  fi
}

expect_setting "$hub" worker_timeout_s 30
expect_setting "$hub" max_action_executing_timeout_s 2700
expect_setting "$hub" executing_sweep_interval_s 30
expect_setting "$hub" unacknowledged_kill_timeout_s 60
expect_setting "$hub" dispatch_ack_timeout_s 20
expect_setting "$hub" client_action_timeout_s 60
expect_setting "$hub" max_job_retries 3
expect_setting "$hub" max_worker_loss_retries 6
expect_setting "$hub" max_timeout_retries 1
expect_setting "$hub" no_worker_action_timeout_s 120
expect_setting "$hub" unsatisfiable_action_timeout_s 300
expect_documented_setting "$hub" max_priority_bypass_s
expect_documented_setting "$hub" hold_after_s
expect_documented_setting "$hub" max_hold_s
expect_documented_setting "$hub" max_held_workers
expect_setting "$hub" execute_stream_heartbeat_s 30
expect_setting "$worker" max_download_timeout_s 600
expect_setting "$worker" max_action_timeout_s 1200
expect_setting "$worker" max_upload_timeout_s 600
expect_setting "$worker" http2_keepalive_interval_s 10
expect_setting "$worker" http2_keepalive_timeout_s 20

# The scheduler's ceiling on an executing action is above everything a healthy
# worker may spend on one, so that the worker's own error is the one reported.
# Below the sum it ends work that would have finished.
worker_budget=$(($(setting "$worker" max_download_timeout_s) + $(setting "$worker" max_action_timeout_s) + $(setting "$worker" max_upload_timeout_s)))
ceiling="$(setting "$hub" max_action_executing_timeout_s)"
if ((ceiling <= worker_budget)); then
  fail "hub.json5's max_action_executing_timeout_s (${ceiling}) must exceed the worker's fetch + command + upload limits (${worker_budget})"
fi

# A worker notices a connection that has stopped answering no later than the
# scheduler evicts a worker it has not heard from. Otherwise it goes on running
# actions for a scheduler that has already given them to another worker.
evict="$(setting "$hub" worker_timeout_s)"
for worker_cfg in "$worker" "$linux_worker"; do
  worker_name="${worker_cfg#"${dir}/nativelink/"}"
  interval="$(settings "$worker_cfg" | sed -n -E 's/^http2_keepalive_interval_s: ([0-9]+),$/\1/p')"
  if [[ ! "$interval" =~ ^[0-9]+$ ]]; then
    fail "${worker_name} must set http2_keepalive_interval_s exactly once, to a number (found: '${interval}')"
    interval=""
  fi
  ka_timeout="$(settings "$worker_cfg" | sed -n -E 's/^http2_keepalive_timeout_s: ([0-9]+),$/\1/p')"
  if [[ ! "$ka_timeout" =~ ^[0-9]+$ ]]; then
    fail "${worker_name} must set http2_keepalive_timeout_s exactly once, to a number (found: '${ka_timeout}')"
    ka_timeout=""
  fi
  if [[ -n "$interval" && -n "$ka_timeout" ]]; then
    notice=$((interval + ka_timeout))
    if ((notice > evict)); then
      fail "${worker_name} notices a dead connection after ${notice}s, later than the hub's worker_timeout_s (${evict}s)"
    fi
  fi

  # The scheduler waits for several keepalives before it calls a worker silent.
  # The worker sends one every half of worker_api_endpoint.timeout.
  keepalive_timeout="$(settings "$worker_cfg" | sed -n -E 's/^timeout: ([0-9]+),$/\1/p')"
  if [[ ! "$keepalive_timeout" =~ ^[0-9]+$ ]]; then
    fail "${worker_name} must set worker_api_endpoint.timeout exactly once, to a number (found: '${keepalive_timeout}')"
  elif ((evict < 4 * keepalive_timeout)); then
    fail "worker_timeout_s (${evict}s) is under eight keepalive intervals for ${worker_name} (timeout ${keepalive_timeout}s, a keepalive every half of it)"
  fi
done

# ---------------------------------------------------------------------------
# Every variable a config expands is set by the unit that starts it.
# ---------------------------------------------------------------------------

variables() {
  settings "$1" | grep -o -E '\$\{[A-Z_]+\}' | tr -d '${}' | sort -u
}

for name in $(variables "$worker"); do
  if ! grep -q -F "<key>${name}</key>" "$plist"; then
    fail "worker-macos.json5 expands \${${name}}, which the launchd plist does not set"
  fi
  if ! grep -q -E "^//   ${name} " "$worker"; then
    fail "worker-macos.json5 expands \${${name}} without describing it in its header"
  fi
done
for name in $(variables "$hub"); do
  # The hub's come from hub.env, which is host configuration and not in the
  # repository, so the header comment is the only place they are listed.
  if ! grep -q -E "^//   ${name} " "$hub"; then
    fail "hub.json5 expands \${${name}} without describing it in its header"
  fi
  if ! grep -q -F "${name}=" "$readme"; then
    fail "README.md's hub.env example does not set ${name}"
  fi
done
grep -q -x 'EnvironmentFile=/home/bduff/nativelink-macos-hub/hub.env' "$hub_unit" ||
  fail "the hub's unit must read hub.env"
grep -q -x 'EnvironmentFile=%h/nativelink-macos-hub/hub.env' "$health_unit" ||
  fail "the health check's unit must read hub.env, where the admin address is"

# ---------------------------------------------------------------------------
# The health check reads what the hub is configured to provide.
# ---------------------------------------------------------------------------

# JSON log lines, which is the only format the check counts events in.
# ---------------------------------------------------------------------------
# Routing. One scheduler serves the macOS and the Linux workers, and the
# OSFamily property is all that keeps an action on the right operating system.
# ---------------------------------------------------------------------------

# Exact matching: with any other type a worker is offered actions whose
# OSFamily differs from its own.
settings "$hub" | grep -q -x 'OSFamily: "exact",' ||
  fail "hub.json5 must match OSFamily exactly: it is what keeps a macOS action off a Linux worker"
settings "$hub" | grep -q -x 'cpu_count: "minimum",' ||
  fail "hub.json5 must treat cpu_count as a minimum property so reservations subtract from worker capacity"
# Every action gets an OSFamily (the client's, or "macos") and a cpu_count
# (the client's, or "1") before it is scheduled. Apply hub.json5's
# modifications with NativeLink's rules ("add" overwrites; a "replace" whose
# property is absent does nothing) and check the results the scheduler sees.
if ! python3 -c '
import json, re, sys

text = open(sys.argv[1]).read()
text = re.sub(r"\$\{[A-Z_]+\}", "x", text)
text = re.sub(r"//[^\n]*", "", text)
text = re.sub(r"([\{,]\s*)([a-zA-Z_][a-zA-Z_0-9]*)(\s*:)", "\\1\"\\2\"\\3", text)
cfg = json.loads(re.sub(r",\s*([}\]])", "\\1", text))
main = next(entry for entry in cfg["schedulers"] if entry["name"] == "MAIN_SCHEDULER")
mods = main["property_modifier"]["modifications"]

def apply(props):
    out = dict(props)
    for modification in mods:
        if "replace" in modification:
            name = modification["replace"]["name"]
            new_name = modification["replace"]["new_name"]
            if name in out:
                out[new_name] = out.pop(name)
        elif "add" in modification:
            out[modification["add"]["name"]] = modification["add"]["value"]
        else:
            raise SystemExit("unknown modification: %s" % (modification,))
    return out

cases = (
    ({}, {"OSFamily": "macos", "cpu_count": "1"}),
    ({"OSFamily": "linux"}, {"OSFamily": "linux", "cpu_count": "1"}),
    ({"cpu_count": "4"}, {"OSFamily": "macos", "cpu_count": "4"}),
    ({"OSFamily": "linux", "cpu_count": "4"}, {"OSFamily": "linux", "cpu_count": "4"}),
)
for incoming, want in cases:
    got = apply(incoming)
    if got != want:
        raise SystemExit("properties %r became %r, expected %r" % (incoming, got, want))
' "$hub"
then
  fail "hub.json5's property_modifier must default omitted OSFamily to macos and omitted cpu_count to 1, and keep explicit OSFamily=linux and cpu_count=4"
fi
# The macOS worker declares the value the default routes to, and a name a
# build can pin. The key is one the hub does not list, so it restricts only
# workers that declare it.
settings "$worker" | grep -q -x 'OSFamily: { values: \["macos"\] },' ||
  fail "worker-macos.json5 must declare OSFamily macos: the hub schedules an untagged action as a macOS action"
settings "$worker" | grep -q -x -F '"worker-host": { values: ["${NL_WORKER_NAME}"] },' ||
  fail "worker-macos.json5 must declare worker-host as its own name: a build pinned to one worker can otherwise land on the worker that declares none"
grep -q -x '## Routing' "$readme" ||
  fail "README.md must keep its \"Routing\" section: hub.json5, the units and the Linux runbook point at it"
grep -q -x '### Slots and CPU counts' "$readme" ||
  fail "README.md must keep its \"Slots and CPU counts\" section: the Linux runbook points at it"
grep -q 'available_platform_properties' "$health" ||
  fail "hub-health.sh must read available_platform_properties.cpu_count so a 4-CPU action is not counted as one free slot per leftover inflight task"
hold_after="$(setting "$hub" hold_after_s)"
max_hold="$(setting "$hub" max_hold_s)"
max_held="$(setting "$hub" max_held_workers)"
unsatisfiable_timeout="$(setting "$hub" unsatisfiable_action_timeout_s)"
if ((hold_after <= 0 || hold_after >= unsatisfiable_timeout)); then
  fail "hub.json5's hold_after_s (${hold_after}) must be positive and below unsatisfiable_action_timeout_s (${unsatisfiable_timeout})"
fi
# 0 is NativeLink's "no limit": pull request builds could starve. At or above
# hub-health.sh's default queue age, an action held back for priority on one
# pool is reported as a stuck scheduler while the other pool has free slots.
priority_bypass="$(setting "$hub" max_priority_bypass_s)"
health_queue_age="$(sed -n 's/^max_queue_age_s="${NL_HEALTH_MAX_QUEUE_AGE_S:-\([0-9]*\)}"$/\1/p' "$health")"
if [[ -z "$health_queue_age" ]]; then
  fail "hub-health.sh no longer sets max_queue_age_s from NL_HEALTH_MAX_QUEUE_AGE_S with a numeric default"
elif ((priority_bypass <= 0 || priority_bypass >= health_queue_age)); then
  fail "hub.json5's max_priority_bypass_s (${priority_bypass}) must be positive and below hub-health.sh's queue age limit (${health_queue_age})"
fi
if ((max_hold < hold_after)); then
  fail "hub.json5's max_hold_s (${max_hold}) must be at least hold_after_s (${hold_after})"
fi
if ((max_held < 2)); then
  fail "hub.json5's max_held_workers (${max_held}) must be at least 2 so both the macOS and Linux pools can hold a worker simultaneously"
fi
grep -q 'reservation_hold' "$readme" ||
  fail "README.md must document reservation_hold and its cost"
grep -q 'waiting for CPUs' "$readme" ||
  fail "README.md must say a 4-CPU action waiting beside 1-3 free CPUs is waiting for CPUs, not a stuck scheduler"
grep -q 'Free slots per worker' "$readme" ||
  fail "README.md must note that Grafana's Free slots per worker panel still counts actions, not CPUs"

grep -q -x 'Environment=NL_LOG=json' "$hub_unit" ||
  fail "the hub's unit must set NL_LOG=json: hub-health.sh reads that format"
# The journal of the unit the hub runs as.
grep -q -x 'ExecStart=%h/nativelink-macos-hub/hub-health.sh --journal-unit nativelink-macos-hub.service' "$health_unit" ||
  fail "the health check must read the journal of nativelink-macos-hub.service"
grep -q 'journalctl --quiet --unit' "$health" ||
  fail "hub-health.sh must pass --quiet to journalctl so an empty window is not '-- No entries --'"
if grep -q -E 'journalctl .*--user' "$health"; then
  fail "hub-health.sh reads the hub's journal, a system unit: journalctl must not pass --user"
fi
# The hub is a system unit (bduff's user manager ran it at oom_score_adj 200
# and the OOM killer took it first); the health timer and slots exporter stay
# user units.
for line in 'User=bduff' 'Group=bduff' 'Restart=always' 'RestartSec=5' 'LimitNOFILE=65536' \
  'RequiresMountsFor=/mnt/cache' 'OOMScoreAdjust=-900' 'MemoryLow=8G' 'MemorySwapMax=0' \
  'Wants=network-online.target' 'After=network-online.target' 'WantedBy=multi-user.target' \
  'ExecStart=/home/bduff/nativelink-macos-hub/nativelink /home/bduff/nativelink-macos-hub/hub.json5'; do
  grep -q -x -F "$line" "$hub_unit" || fail "the hub's system unit must contain: ${line}"
done
if grep -q -x 'WantedBy=default.target' "$hub_unit"; then
  fail "the hub's unit is a system unit: it must be WantedBy=multi-user.target, not default.target"
fi
for f in "$textfile" "$slots_exporter"; do
  if grep -v -E '^[[:space:]]*(#|""")' "$f" | grep -q -E '"?systemctl"?.*--user'; then
    fail "$(basename "$f") reads the hub, a system unit: systemctl must not pass --user"
  fi
done
grep -q -F 'sudo_copy_if_changed "$REPO/nativelink-macos-hub.service" /etc/systemd/system/nativelink-macos-hub.service 644' "$readme" ||
  fail "README.md must install the hub's unit under /etc/systemd/system with sudo_copy_if_changed"
if grep -q -E 'systemctl --user [a-z-]+ (--now )?nativelink-macos-hub\.service|journalctl --user --unit nativelink-macos-hub\.service|\.config/systemd/user/nativelink-macos-hub\.service 644' "$readme"; then
  fail "README.md must not install or drive the hub as a user unit"
fi

# The Linux worker on the hub's host: its limits keep a compile burst inside
# the worker's cgroup.
hw="${dir}/nativelink/headcrash-worker"
for line in 'MemoryHigh=32G' 'MemoryMax=36G' 'OOMScoreAdjust=300'; do
  grep -q -x -F "$line" "${hw}/nativelink-worker.service.d/memory.conf" ||
    fail "headcrash's memory.conf must contain: ${line}"
done
grep -q -x -F 'ExecStart=%h/nativelink/nativelink %h/nativelink/worker.json5' "${hw}/nativelink-worker.service.d/60-v1.8.conf" ||
  fail "headcrash's 60-v1.8.conf must start the installed worker binary"
grep -q -x -F '        max_inflight_tasks: 16,' "${hw}/worker.json5" ||
  fail "headcrash's worker.json5 must run 16 slots"
grep -q -F 'cpu_count: { values: ["16"] }' "${hw}/worker.json5" ||
  fail "headcrash's cpu_count must equal its slots"
host_dropins="${hw}/host"
for line in 'MemoryHigh=16G' 'MemoryMax=20G' 'Nice=10' 'CPUWeight=20' 'IOWeight=20'; do
  grep -q -x -F "$line" "${host_dropins}/buildkite-agent.service.d/50-coordinator.conf" ||
    fail "headcrash's buildkite-agent drop-in must contain: ${line}"
done
for line in \
  'MemoryMax=2G' \
  'Environment=GF_SERVER_HTTP_PORT=3000' \
  'Environment=GF_AUTH_ANONYMOUS_ENABLED=true' \
  'Environment=GF_AUTH_ANONYMOUS_ORG_ROLE=Viewer' \
  'Environment=GF_USERS_ALLOW_SIGN_UP=false' \
  'Environment=GF_ANALYTICS_REPORTING_ENABLED=false' \
  'Environment=GF_ANALYTICS_CHECK_FOR_UPDATES=false' \
  'Environment=GF_ANALYTICS_CHECK_FOR_PLUGIN_UPDATES=false'; do
  grep -q -x -F "$line" "${host_dropins}/grafana-server.service.d/50-coordinator.conf" ||
    fail "headcrash's grafana-server drop-in must contain: ${line}"
done
for line in \
  'RequiresMountsFor=/var/lib/prometheus' \
  'ExecStart=' \
  'ExecStart=/usr/local/bin/prometheus $ARGS' \
  'MemoryMax=4G' \
  'Nice=5'; do
  grep -q -x -F "$line" "${host_dropins}/prometheus.service.d/50-coordinator.conf" ||
    fail "headcrash's prometheus drop-in must contain: ${line}"
done
for line in 'MemoryMax=1G' 'Nice=5'; do
  grep -q -x -F "$line" "${host_dropins}/otelcol-contrib.service.d/50-coordinator.conf" ||
    fail "headcrash's otelcol-contrib drop-in must contain: ${line}"
done
grep -q -F 'sudo diff -u <live> <repo>' "$readme" ||
  fail "README.md must instruct diffing each drop-in against the live file before copying"
for unit in buildkite-agent grafana-server prometheus otelcol-contrib; do
  grep -q -F "sudo_copy_if_changed \"\$HOST/${unit}.service.d/50-coordinator.conf\"" "$readme" ||
    fail "README.md must install headcrash's ${unit} 50-coordinator.conf with sudo_copy_if_changed"
done
grep -q -F '~61 GiB' "$readme" ||
  fail "README.md must document headcrash's ~61 GiB RAM"
grep -q -F 'hub ~8G protected' "$readme" ||
  fail "README.md must document the hub ~8G protected budget"
grep -q -F 'Linux worker ≤36G' "$readme" ||
  fail "README.md must document the worker ≤36G budget"
grep -q -F 'Buildkite agents ≤20G' "$readme" ||
  fail "README.md must document the Buildkite ≤20G budget"
grep -q -F 'observability ~3G' "$readme" ||
  fail "README.md must document the observability ~3G budget"
if grep -q 'empiricist' "${hw}/nativelink-worker.service"; then
  fail "headcrash's nativelink-worker.service must not name empiricist as the hub"
fi
grep -q -F '/swap2.img' "$readme" ||
  fail "README.md must document the host's swap files"

grep -q -x 'OnUnitActiveSec=1min' "$health_timer" ||
  fail "the health check must run every minute"
# The scheduler by the name the admin API knows it under.
scheduler="$(sed -n -E 's/^SCHEDULER_NAME="([A-Z_]+)"$/\1/p' "$health")"
if [[ -z "$scheduler" ]] || ! settings "$hub" | grep -q -x "name: \"${scheduler}\","; then
  fail "hub-health.sh asks the admin API about scheduler '${scheduler}', which hub.json5 does not define"
fi
# The admin API and a status page on the loopback listener, and the status
# page on the client port too, for a CI step's probe.
settings "$hub" | grep -q -x 'services: { admin: {}, health: {} },' ||
  fail "hub.json5 must serve the admin API and a status page on the admin listener"
if [[ "$(settings "$hub" | grep -c -x 'health: {},')" != "1" ]]; then
  fail "hub.json5 must serve a status page on the client listener: CI's probe asks it"
fi
# The check must never act on what it finds: no command that restarts, stops
# or signals something, at the start of a line or after a shell operator.
if grep -v -E '^[[:space:]]*#' "$health" |
  grep -q -E '(^|\|\||&&|;|\$\()[[:space:]]*(systemctl|launchctl|kill|pkill|killall)[[:space:]]'; then
  fail "hub-health.sh must only report: it must not restart, stop or signal anything"
fi
if cat "$health_unit" "$hub_unit" "$health_timer" "$textfile_unit" "$textfile_timer" "$slots_unit" | grep -v -E '^[[:space:]]*#' |
  grep -q -E 'OnFailure|RuntimeMaxSec|WatchdogSec|OnCalendar'; then
  fail "no unit may restart the hub on a schedule or on a failed health check"
fi

# ---------------------------------------------------------------------------
# Hub restart exporter (textfile) and slots/CAS exporter.
# ---------------------------------------------------------------------------

# The new namespace shares disk with the retained raw CAS. The old single-CAS
# sizing rule cannot be used until the owner removes the rollback namespace.
grep -q -F 'Large partition physical cap; reserve retained' "$hub" ||
  fail "hub.json5 must reserve the retained raw CAS before sizing the new CAS"
grep -q -F '300 GB small CAS, 20 GB AC' "$hub" ||
  fail "hub.json5 must reserve space for the action cache"

# Restart exporter: reads the system unit as root, writes node_exporter's
# textfile directory atomically, never restarts the hub.
grep -q -x 'OnUnitActiveSec=30s' "$textfile_timer" ||
  fail "the hub restart exporter must run every 30 s"
grep -q -x 'Type=oneshot' "$textfile_unit" ||
  fail "nativelink-hub-textfile.service must be oneshot"
grep -q -x 'After=nativelink-macos-hub.service' "$textfile_unit" ||
  fail "nativelink-hub-textfile.service must be ordered after nativelink-macos-hub.service"
if grep -q 'user@1000\.service' "$textfile_unit"; then
  fail "nativelink-hub-textfile.service must not reference user@1000.service"
fi
grep -q -x 'ExecStart=/home/bduff/nativelink-macos-hub/hub-textfile-metrics.sh' "$textfile_unit" ||
  fail "the restart exporter's system unit must run hub-textfile-metrics.sh"
grep -q 'mktemp' "$textfile" && grep -q -F 'mv "$tmp" "$OUT"' "$textfile" ||
  fail "hub-textfile-metrics.sh must write the textfile atomically (temp file, then mv)"
if grep -q 'HUB_USER' "$textfile"; then
  fail "hub-textfile-metrics.sh must not define dead HUB_USER / NL_HUB_USER"
fi
if grep -v -E '^[[:space:]]*#' "$textfile" | grep -q -E 'systemctl.*(restart|stop|kill|disable)'; then
  fail "hub-textfile-metrics.sh must only read the hub unit: it must not restart or stop it"
fi

# Slots/store exporter: loopback only, constant-cost volume accounting;
# mutations and occupancy are measured by the native store.
grep -q -x 'EnvironmentFile=%h/nativelink-macos-hub/hub.env' "$slots_unit" ||
  fail "the slots exporter's unit must read hub.env, where the admin address is"
grep -q -x 'ExecStart=/usr/bin/python3 %h/nativelink-macos-hub/worker-slots-exporter.py' "$slots_unit" ||
  fail "the slots exporter's unit must start worker-slots-exporter.py"
grep -q -x 'MemoryMax=200M' "$slots_unit" ||
  fail "the slots exporter's unit must set MemoryMax=200M"
grep -q -F 'HTTPServer(("127.0.0.1", 9108), H)' "$slots_exporter" ||
  fail "worker-slots-exporter.py must listen on 127.0.0.1:9108"
if grep -q -E 'HTTPServer\(\("0\.0\.0\.0"' "$slots_exporter"; then
  fail "worker-slots-exporter.py must not bind non-loopback"
fi
grep -q -F '/admin/scheduler/MAIN_SCHEDULER/workers' "$slots_exporter" ||
  fail "worker-slots-exporter.py must ask the admin API about MAIN_SCHEDULER"
repo="$(sed -n -E 's/^NATIVELINK_REPOSITORY="([^"]+)"$/\1/p' "$build")"
version="$(sed -n -E 's/^NATIVELINK_VERSION="([0-9.]+)"$/\1/p' "$build")"
commit="$(sed -n -E 's/^NATIVELINK_COMMIT="([0-9a-f]{40})"$/\1/p' "$build")"
if [[ "$repo" != "https://github.com/spinyfin/nativelink" ]]; then
  fail "build-worker.sh must set NATIVELINK_REPOSITORY to https://github.com/spinyfin/nativelink (found: '${repo}')"
fi
if [[ -z "$version" || -z "$commit" ]]; then
  fail "build-worker.sh must pin NATIVELINK_VERSION and NATIVELINK_COMMIT"
fi
reported_version="${version}+spinyfin.${commit:0:12}"

# Routine copies must not install the zstd hub.json5 under a binary that
# cannot parse it (Restart=always would crash-loop the hub). During the fork
# transition, accept either the fork version format (+spinyfin.<12-char-sha>)
# or the legacy patched marker pair.
# Check the actual hub.json5 transition gate blocks in README.md accept
# +spinyfin.<12-char-sha> and legacy zstd-at-rest.size-partitioning +
# cache-events, and reject 0.0.0, bare 1.8.6, incomplete legacy markers, and
# short fork SHAs. Extracting and executing the documented blocks directly
# avoids a mirror copy that could drift from README.md.
# Note: use python3 -c rather than a bash heredoc because the test sandbox
# denies heredoc temp files on macOS.
python3 -c '
import re, subprocess, sys
text = open(sys.argv[1]).read()

# hub.json5 may only be installed by this checkout\x27s pinned fork build. The
# gates execute against candidate versions below, including the previous pin,
# which also has the legacy zstd markers but rejects the new scheduler field.
config_pattern = re.compile(
    r"(if \[\[ \"\$hub_commit\" =~\s+\^\[0-9a-f\]\{40\}\$ \]\] &&\s+"
    r"printf \x27%s\\n\x27 \"\$hub_version\" \| grep -qE \"[^\"]*\";\s*then)",
    re.S,
)
config_gates = [" ".join(match.group(1).splitlines()) for match in config_pattern.finditer(text)]
if len(config_gates) != 2:
    sys.exit(f"expected 2 pinned-commit hub.json5 version gates in README.md, found {len(config_gates)}")

commit = sys.argv[2]
previous_pin = "8f78cbfd5660"
earlier_fork_pin = "6b724d41e9af"
legacy = "nativelink 1.8.6+compressed-restart.duration-buckets.zstd-at-rest.size-partitioning.compressed-flow.shard-wire.grpc-wire-retry.workload-metrics.cache-events.store-lookups.fast-startup"
config_cases = [
    (f"nativelink {sys.argv[3]}+spinyfin.{commit[:12]}", commit, True),
    (f"nativelink {sys.argv[3]}+spinyfin.{previous_pin}", commit, False),
    (f"nativelink {sys.argv[3]}+spinyfin.{earlier_fork_pin}", commit, False),
    (f"nativelink {sys.argv[3]}+spinyfin.{commit[:12]}0", commit, False),
    (legacy, commit, False),
    ("nativelink 0.0.0", commit, False),
    ("nativelink 1.8.6", commit, False),
    ("", commit, False),
    (f"nativelink {sys.argv[3]}+spinyfin.{commit[:12]}", "", False),
    (f"nativelink {sys.argv[3]}+spinyfin.{commit[:12]}", "not-a-commit", False),
]
for idx, gate_cond in enumerate(config_gates, start=1):
    for version, gate_commit, accepted in config_cases:
        script = "hub_version=\"$1\"; hub_commit=\"$2\"; " + gate_cond + " exit 0; else exit 1; fi"
        actual = subprocess.run(["bash", "-c", script, "_", version, gate_commit]).returncode == 0
        if actual != accepted:
            sys.exit(f"README.md pinned-commit hub.json5 gate #{idx} accepted={actual}: version {version!r}, commit {gate_commit!r}")

# worker-slots-exporter.py only needs a zstd-capable binary, so its separate
# gate still accepts any fork build and the legacy transition binary.
exporter_pattern = re.compile(r"(if printf \x27%s\\n\x27 \"\$hub_version\".*?;\s*then)", re.S)
exporter_gates = [" ".join(match.group(1).splitlines()) for match in exporter_pattern.finditer(text)]
if len(exporter_gates) != 2:
    sys.exit(f"expected 2 zstd exporter gates in README.md, found {len(exporter_gates)}")
ok_versions = [
    f"nativelink {sys.argv[3]}+spinyfin.{commit[:12]}",
    f"nativelink {sys.argv[3]}+spinyfin.{previous_pin}",
    f"nativelink {sys.argv[3]}+spinyfin.{earlier_fork_pin}",
    legacy,
]
bad_versions = [
    "nativelink 0.0.0",
    "nativelink 1.8.6",
    "nativelink 1.8.6+zstd-at-rest.size-partitioning",
    "nativelink 1.8.6+cache-events",
    "nativelink 1.8.6+spinyfin.short",
]
for idx, gate_cond in enumerate(exporter_gates, start=1):
    script = "hub_version=\"$1\"; " + gate_cond + " exit 0; else exit 1; fi"
    for ver in ok_versions:
        if subprocess.run(["bash", "-c", script, "_", ver]).returncode != 0:
            sys.exit(f"README.md zstd exporter gate #{idx} rejected valid version: {ver}")
    for ver in bad_versions:
        if subprocess.run(["bash", "-c", script, "_", ver]).returncode == 0:
            sys.exit(f"README.md zstd exporter gate #{idx} accepted invalid version: {ver}")

copy_gates = re.findall(
    r"if \[\[ \"\$hub_config_compatible\" == 1 \]\]; then\n\s*copy_if_changed [^\n]*hub\.json5",
    text,
)
if len(copy_gates) != 2:
    sys.exit(f"expected both hub.json5 copies to use the pinned-commit gate, found {len(copy_gates)}")
if re.search(r"if \[\[ \"\$hub_has_zstd\" == 1 \]\]; then\s*\n\s*copy_if_changed [^\n]*hub\.json5", text):
    sys.exit("hub.json5 must not use the zstd exporter gate: legacy zstd binaries reject max_priority_bypass_s")
' "$readme" "$commit" "$version" || fail "README.md hub.json5 version gate check failed"
grep -q -F 'if [[ "$hub_has_zstd" == 1 ]]; then' "$readme" ||
  fail "README.md's routine sync must install worker-slots-exporter.py only when the hub binary passes the zstd gate"
# Metrics come from the native map. The exporter must not stat/walk blobs
# or classify filesystem renames as LRU removals.
if grep -q -E 'os.scandir|inotify_add_watch|target=_scan_loop' "$slots_exporter"; then
  fail "store sizing must use native metrics instead of a full filesystem walk"
fi
if grep -v -E '^[[:space:]]*(#|")' "$slots_exporter" | grep -q -E 'systemctl.*restart|systemctl.*stop'; then
  fail "worker-slots-exporter.py must only read: it must not restart or stop the hub"
fi
grep -q -F 'journalctl --unit nativelink-macos-hub.service --output json --all --lines=1' "$readme" ||
  fail "README.md must describe the JSON journal access check with --all"
grep -q -F -e '--follow --no-tail --after-cursor <cursor>' "$readme" ||
  fail "README.md must describe the cursor-based journal follower (--follow --no-tail --after-cursor)"
# The exporter's journal counters and hub-health.sh's awk classifier read the
# same NativeLink message strings. Pin them together so a NativeLink reword
# cannot leave the counters at 0 (which the alerts read as healthy) while
# hub-health.sh still trips, or the reverse.
for msg in \
  '"message":"Worker timed out, removing from pool"' \
  '"message":"Worker did not acknowledge a kill in time, removing from pool"' \
  '"message":"Timing out operation"'
do
  grep -q -F "$msg" "$health" ||
    fail "hub-health.sh must classify ${msg}"
  grep -q -F "$msg" "$slots_exporter" ||
    fail "worker-slots-exporter.py must classify ${msg}"
done
grep -q -x '## Hub metrics' "$readme" ||
  fail "README.md must keep its \"Hub metrics\" section"
grep -q -F 'copy_if_changed' "$readme" && grep -q -F 'cmp -s' "$readme" ||
  fail "README.md install steps must copy a file only when content differs (identical content is a no-op)"
grep -q -x '## Installing or updating hub files' "$readme" ||
  fail "README.md must keep its \"Installing or updating hub files\" section"

# ---------------------------------------------------------------------------
# One NativeLink fork commit: the build script, configs, and runbook agree.
# ---------------------------------------------------------------------------

if grep -q -E '^PATCHES=\(' "$build"; then
  fail "build-worker.sh must not define a PATCHES array after switching to the spinyfin/nativelink fork"
fi
if grep -q -F 'TraceMachina/nativelink' "$build"; then
  fail "build-worker.sh must not reference TraceMachina/nativelink after switching to the spinyfin/nativelink fork"
fi

grep -q -F "nativelink ${reported_version}" "$readme" ||
  fail "README.md does not name the version fork-built binaries report (nativelink ${reported_version})"
grep -q -F "$commit" "$readme" ||
  fail "README.md does not name the pinned commit ${commit}"
for file in "$hub" "$worker"; do
  grep -q -F "$version" "$file" || fail "$(basename "$file") does not say which NativeLink version it is for (${version})"
done

# ---------------------------------------------------------------------------
# No address is written into the repository.
# ---------------------------------------------------------------------------

if [[ -e "${dir}/nativelink/hub.env" ]]; then
  fail "hub.env names listen addresses and must not be in the repository"
fi

for file in "$hub" "$worker" "$plist" "$hub_unit" "$health_unit" "$health_timer" "$textfile" "$textfile_unit" "$textfile_timer" "$slots_exporter" "$slots_unit" "$readme" "$grafana_overview" "$grafana_alerts" "${dir}/grafana/dashboards/nativelink-workers.json" "${dir}/grafana/dashboards/buildkite-pipelines.json" "${dir}/grafana/provisioning/nativelink.yaml" \
  "${hw}/nativelink-worker.service.d/memory.conf" \
  "${host_dropins}/buildkite-agent.service.d/50-coordinator.conf" \
  "${host_dropins}/grafana-server.service.d/50-coordinator.conf" \
  "${host_dropins}/prometheus.service.d/50-coordinator.conf" \
  "${host_dropins}/otelcol-contrib.service.d/50-coordinator.conf"; do
  # Loopback is the one address that is the same on every host.
  if grep -o -E '([0-9]{1,3}\.){3}[0-9]{1,3}' "$file" | grep -v -x -q '127\.0\.0\.1'; then
    fail "$(basename "$file") contains an IP address; addresses are host configuration"
  fi
  if grep -q -E 'grpcs?://[a-z0-9]' "$file"; then
    fail "$(basename "$file") names a remote endpoint"
  fi
done

# ---------------------------------------------------------------------------
# Grafana dashboard and alerting rules.
# ---------------------------------------------------------------------------

if ! python3 -c '
import ast
import json
import re
import sys

dash_path, alert_path, hosts_path, hub_json_path = sys.argv[1:5]
with open(dash_path) as f:
    dash = json.load(f)

hosts_doc = json.loads(open(hosts_path).read())
hub_doc = json.loads(open(hub_json_path).read())
static_names = {h["name"] for h in hosts_doc["hosts"]}
ephemeral_names = {h["name"] for h in hosts_doc.get("ephemeral_hosts", [])}
assert ephemeral_names.isdisjoint(static_names), (
    f"ephemeral hosts must not also appear in static hosts: {ephemeral_names & static_names}"
)
assert "ephemeral_workers" not in hub_doc, "production hub.json must ship inert"
assert hub_doc["expected_workers"] == len(hosts_doc["hosts"]), (
    hub_doc["expected_workers"],
    len(hosts_doc["hosts"]),
)

from pathlib import Path
preview_text = (Path(dash_path).parent.parent / "preview-alerts.py").read_text()
ast.parse(preview_text)
assert "omit=(\"nativelink_hub_start_time_seconds\",)" in preview_text
assert "omit=(\"nativelink_hub_expected_workers\",)" in preview_text
assert "omit=(\"nativelink_hub_unexpected_workers\",)" in preview_text
assert "nativelink_hub_unexpected_workers" in preview_text
assert "node_textfile_mtime_seconds=\"time() - 180\"" in preview_text
assert "nativelink_hub_start_time_seconds_changes" in preview_text
assert "nl-hub-version-drift" in preview_text
assert "nl-worker-rollout-failed" in preview_text
assert "buildkite_jobs_finished_total" in preview_text
for path in Path(dash_path).parent.glob("*.json"):
    other = json.loads(path.read_text())
    assert other["uid"] and other["panels"], path

uid = dash.get("uid")
assert uid == "nativelink-overview", f"unexpected uid: {uid}"
panels = dash.get("panels", [])
ids = [p.get("id") for p in panels]
assert len(ids) == len(set(ids)), "duplicate panel ids in nativelink-overview.json"
assert len(panels) >= 50, f"expected >= 50 panels (37 original + new monitoring panels), got {len(panels)}"
for orig_id in (1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138):
    assert orig_id in ids, f"original panel id {orig_id} missing"

all_exprs = "\n".join(
    t.get("expr", "")
    for p in panels
    for t in p.get("targets", [])
)
for metric in (
    "nativelink_hub_status_up",
    "nativelink_hub_status_duration_seconds",
    "nativelink_hub_connected_workers",
    "nativelink_hub_store_health_timeouts_total",
    "nativelink_hub_worker_kill_ack_evictions_total",
    "nativelink_hub_scheduler_action_timeouts_total",
    "nativelink_hub_action_kills_total",
    "nativelink_hub_command_timeouts_total",
    "nativelink_hub_compressed_upload_decoded_size_errors_total",
    "nativelink_hub_cache_used_bytes",
    "node_disk_io_time_seconds_total",
    "node_disk_write_time_seconds_total",
    "node_pressure_io_stalled_seconds_total",
    "node_memory_SwapFree_bytes",
    "nativelink_hub_memory_current_bytes",
    "nativelink_hub_running_release_build_number",
    "nativelink_hub_latest_approved_release_build_number",
    "nativelink_hub_latest_built_release_build_number",
):
    assert metric in all_exprs, f"dashboard missing metric {metric}"

with open(alert_path) as f:
    alert_text = f.read()

assert "apiVersion: 1" in alert_text
assert "PBFA97CFB590B2093" in alert_text
assert "executionErrorState" not in alert_text, (
    "nativelink-hub.yaml must not use the legacy dashboard-panel key "
    "executionErrorState; Grafana file provisioning reads execErrState"
)
for uid in (
    "nl-hub-store-health-timeout",
    "nl-hub-status-probe-failed",
    "nl-hub-workers-below-normal",
    "nl-hub-kills-timeouts-burst",
    "nl-hub-sched-timeouts-evictions",
    "nl-hub-decoded-size-error",
    "nl-hub-cache-disk-full",
    "nl-hub-restart-loop",
    "nl-hub-monitoring-unavailable",
    "nl-hub-version-drift",
    "nl-worker-rollout-failed",
):
    assert f"uid: {uid}" in alert_text, f"missing alert rule uid {uid}"
rule_uids = re.findall(r"^\s+- uid: (\S+)", alert_text, re.M)
exec_err = re.findall(r"^\s+execErrState:\s*(\S+)", alert_text, re.M)
assert len(rule_uids) == len(exec_err) and rule_uids, (rule_uids, exec_err)
assert all(state == "Alerting" for state in exec_err), exec_err
assert "changes(nativelink_hub_start_time_seconds[30m])" in alert_text
assert "absent(nativelink_hub_start_time_seconds)" in alert_text
assert "absent(nativelink_hub_expected_workers)" in alert_text
assert "node_textfile_mtime_seconds{file=~\".*nativelink_hub.prom\"}" in alert_text
for m in re.finditer(r"panelId:\s*(\d+)", alert_text):
    pid = int(m.group(1))
    assert pid in ids, f"alert rule references nonexistent panelId {pid}"
' "$grafana_overview" "$grafana_alerts" "${dir}/nativelink/release/hosts.json" "${dir}/nativelink/release/hub.json"; then
  fail "Grafana dashboard or alerting validation failed"
fi

# The developer-side bound on a silent hub is this script, and it must still
# produce the same workspace-status keys every other build uses.
if [[ ! -x "$dev_watchdog" ]]; then
  fail "dev-remote-workspace-status.sh must exist and be executable"
fi
if ! grep -q 'exec "$original"' "$dev_watchdog" && ! grep -q 'exec "$original" "$@"' "$dev_watchdog"; then
  fail "dev-remote-workspace-status.sh must exec the original workspace-status command"
fi
if ! grep -q 'dev-remote-workspace-status.sh' "$readme"; then
  fail "README.md must name the developer status watchdog"
fi
if [[ ! -f "$remote_status" ]]; then
  fail "remote-status.sh must exist"
fi
if ! grep -q 'source "${here}/remote-status.sh"' "$dev_watchdog"; then
  fail "dev-remote-workspace-status.sh must source remote-status.sh"
fi
if ! grep -q 'ci-env.sh' "$readme" || ! grep -q 'repobin and checkleft' "$readme"; then
  fail "README.md must say the CI step watchdog covers bazel clients repobin and checkleft launch"
fi
if ! grep -q '~2 to 3.3 min (derived: 8 bad checks in a row)' "$readme"; then
  fail "README.md must mark the during-a-build bound as derived"
fi

# ---------------------------------------------------------------------------
# remote-status.sh: endpoint parsing, TCP-then-HTTP probe, stuck classification.
# ---------------------------------------------------------------------------
# shellcheck source=../remote-status.sh
source "$remote_status"

expect_equal() {
  if [[ "$1" != "$2" ]]; then
    fail "$3: expected '$1', got '$2'"
  fi
}

expect_host_port() {
  local actual
  if ! actual="$(remote_status_endpoint_host_port "$2")"; then
    fail "endpoint '$2': expected '$1', call failed"
    return
  fi
  expect_equal "$1" "$actual" "endpoint '$2'"
}

expect_malformed() {
  local stdout
  if stdout="$(remote_status_endpoint_host_port "$1")"; then
    fail "endpoint '$1': expected failure, succeeded with '${stdout}'"
    return
  fi
  if [[ -n "$stdout" ]]; then
    fail "endpoint '$1': a failing call must print nothing on stdout, printed '${stdout}'"
  fi
}

expect_host_port "executor.test 50051" "grpc://executor.test:50051"
expect_host_port "executor.test 443" "grpcs://executor.test:443"
expect_host_port "100.64.0.7 50051" "grpc://100.64.0.7:50051"
expect_host_port "::1 50051" "grpc://[::1]:50051"
expect_malformed "executor.test:50051"
expect_malformed "http://executor.test:50051"
expect_malformed "grpc://executor.test"
expect_malformed "grpc://:50051"
expect_malformed "grpc://executor.test:port"
expect_malformed "grpc://executor.test:50051/instance"
expect_malformed "grpc://executor test:50051"
expect_malformed "grpc://:"

tmp="${TEST_TMPDIR:?}"
nc_calls="${tmp}/nc-calls"
nc_status=0
nc() {
  printf '%s\n' "$*" >> "$nc_calls"
  return "$nc_status"
}

curl_calls="${tmp}/curl-calls"
curl_http=200
curl_fail_exit=""
curl() {
  printf '%s\n' "$*" >> "$curl_calls"
  printf '%s' "$curl_http"
  if [[ -n "$curl_fail_exit" ]]; then
    return "$curl_fail_exit"
  fi
  if [[ "$curl_http" == "000" ]]; then
    return 28
  fi
  return 0
}

: > "$nc_calls"
expect_equal "0" "$(remote_status_tcp_reachable darwin hub.test 50051 5 && echo 0 || echo 1)" "tcp reachable"
expect_equal "-z -G 5 hub.test 50051" "$(cat "$nc_calls")" "darwin nc flags"
: > "$nc_calls"
remote_status_tcp_reachable linux hub.test 50051 5 || true
expect_equal "-z -w 5 hub.test 50051" "$(cat "$nc_calls")" "linux nc flags"
nc_status=1
expect_equal "1" "$(remote_status_tcp_reachable darwin hub.test 50051 5 && echo 0 || echo 1)" "tcp unreachable"
nc_status=0

: > "$curl_calls"
expect_equal "200" "$(remote_status_http "grpc://hub.test:50051" "hub.test" 50051 10)" "http 200"
expect_equal \
  "--silent --output /dev/null --max-time 10 --write-out %{http_code} http://hub.test:50051/status" \
  "$(cat "$curl_calls")" "http curl args"
curl_http=000
expect_equal "timeout" "$(remote_status_http "grpc://hub.test:50051" "hub.test" 50051 10)" "http timeout"
curl_fail_exit=52
expect_equal "curl:52" "$(remote_status_http "grpc://hub.test:50051" "hub.test" 50051 10)" "http curl 52"
curl_fail_exit=""
curl_http=503
expect_equal "503" "$(remote_status_http "grpc://hub.test:50051" "hub.test" 50051 10)" "http 503"
curl_http=200
expect_equal "200" "$(remote_status_http "grpcs://hub.test:443" "hub.test" 443 10)" "https"

nc_status=1
: > "$curl_calls"
expect_equal "unreachable" "$(remote_status_probe "grpc://hub.test:50051" darwin 5 10)" "probe unreachable"
expect_equal "" "$(cat "$curl_calls")" "probe unreachable: curl was not run"
if remote_status_stuck unreachable; then
  fail "unreachable must not be stuck"
fi
nc_status=0
curl_http=000
expect_equal "timeout" "$(remote_status_probe "grpc://hub.test:50051" darwin 5 10)" "probe timeout after connect"
if ! remote_status_stuck timeout; then
  fail "timeout must be stuck"
fi
if ! remote_status_stuck 503; then
  fail "503 must be stuck"
fi
if remote_status_stuck "curl:52"; then
  fail "curl:52 must not be stuck"
fi
if remote_status_stuck 200; then
  fail "200 must not be stuck"
fi

if [[ "$failures" -ne 0 ]]; then
  echo "${failures} assertion(s) failed" >&2
  exit 1
fi
echo "ok"
