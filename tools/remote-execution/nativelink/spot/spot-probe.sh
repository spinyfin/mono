#!/usr/bin/env bash
# Usage: spot-probe.sh {probe|refuse-compile}
set -euo pipefail
mode=${1:?probe or refuse-compile}
host=${NL_CHECK_HOST:-$(hostname -s)}
. "$HOME/nativelink/hub-endpoint.env"
cd "$HOME/mono-re"
id="$(date +%s)_$$"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/spot-probe.XXXXXX"); trap 'rm -rf "$tmp"' EXIT
startup=(--nohome_rc --output_user_root=/mnt/ephemeral/bazel-gate/output --bazelrc=.ci.bazelrc)
flags=(
  --config=ci-linux --config=ci-remote-linux
  --repository_cache=/mnt/ephemeral/bazel-gate/repo_cache
  --disk_cache=/mnt/ephemeral/bazel-gate/disk_cache
  --remote_executor="grpc://${NL_SPOT_HUB_HOST}:50051"
  --remote_cache="grpc://${NL_SPOT_HUB_HOST}:50051"
  --remote_default_exec_properties="worker-host=$host"
)
case "$mode" in
probe)
  bazel "${startup[@]}" test "${flags[@]}" \
    --spawn_strategy=local --strategy=TestRunner=remote \
    --test_env="NL_SPOT_PROBE_ID=$id" --build_event_json_file="$tmp/bep.json" \
    //tools/test-sandbox/...
  python3 -c '
import json, sys
with open(sys.argv[1]) as f:
    events = [json.loads(line) for line in f if line.strip()]
results = [(e["id"]["testResult"]["label"], e["testResult"]) for e in events if "testResult" in e]
bad = [label for label, r in results
       if r.get("status") != "PASSED" or r.get("cachedLocally")
       or (r.get("executionInfo") or {}).get("strategy") != "remote"
       or (r.get("executionInfo") or {}).get("cachedRemotely")]
if not results or bad:
    sys.exit(f"SPOT_PROBE_FAILED: {len(results)} results; not executed remotely: {bad}")
print(f"SPOT_PROBE_OK {len(results)} tests executed remotely")
' "$tmp/bep.json"
  ;;
refuse-compile)
  # The unique --cfg gives the compile a new digest, so no cache can answer it.
  # Bound the wait so a stalled hub or larger unsatisfiable_action_timeout_s cannot hang.
  python3 -c '
import subprocess, sys
from collections import deque
log_path = sys.argv[1]
try:
    timeout_s = int(sys.argv[2])
except ValueError:
    sys.exit(f"ERROR: invalid NL_SPOT_REFUSAL_TIMEOUT_S={sys.argv[2]!r}; expected 1..900")
if not (1 <= timeout_s <= 900):
    sys.exit(f"ERROR: NL_SPOT_REFUSAL_TIMEOUT_S={timeout_s} out of bounds (expected 1..900)")
try:
    with open(log_path, "w") as log:
        proc = subprocess.run(["bazel", *sys.argv[3:]], stdout=log, stderr=subprocess.STDOUT, timeout=timeout_s, check=False)
except subprocess.TimeoutExpired:
    with open(log_path) as log:
        sys.stderr.writelines(deque(log, maxlen=40))
    sys.exit(f"ERROR: timed out waiting for the hub to refuse the compile after {timeout_s}s")
if proc.returncode == 0:
    with open(log_path) as log:
        sys.stderr.writelines(deque(log, maxlen=40))
    sys.exit("ERROR: a compile pinned to the Spot host succeeded")
' "$tmp/log" "${NL_SPOT_REFUSAL_TIMEOUT_S:-420}" "${startup[@]}" build "${flags[@]}" \
    --spawn_strategy=remote \
    --@rules_rust//rust/settings:extra_rustc_flag="--cfg=nl_spot_refusal_$id" \
    //tools/test-sandbox:hermeticity_guard_test
  grep 'Action cannot be scheduled' "$tmp/log" || { tail -40 "$tmp/log"; echo 'ERROR: inconclusive: the hub did not refuse the compile'; exit 1; }
  echo "SPOT_COMPILE_REFUSED_OK $host"
  ;;
*) echo "unknown mode $mode"; exit 2 ;;
esac
