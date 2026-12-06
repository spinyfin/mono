# Mac worker disk budget: evidence and rollout

The [host budget table](README.md#disk-budgets-to-install) accounts for the indexed CAS, executable variants, concurrent work, Buildkite output bases and the rest of the host. This change ships inert until the repo owner installs the config/plist and Grafana rules below. It needs no new worker binary and performs no live cleanup automatically.

## Why 40 GB became about 80 GB

Read-only inspection of rascal on 2026-12-06 returned:

```text
du -sk ~/nativelink/v1.8/store/*
39229324  store/content
38926520  store/content.exec
4         store/content.flush_sentinel
65664     store/tmp
```

The live plist set `NL_WORKER_STORE_MAX_BYTES=40000000000` and ten slots. The old repo config passed that value directly to `eviction_policy.max_bytes`, so substitution was working. The pinned NativeLink [filesystem store source](https://github.com/TraceMachina/nativelink/blob/37f3b206a8e6d55613abae2b18a0665fff24e096/nativelink-store/src/filesystem_store.rs) explains this in `ExecutableVariantRemover`: executable variants are outside the eviction map; removing them when the indexed digest is evicted bounds resident storage to roughly twice `max_bytes`. `create_executable_variant` copies the original to a separate read-only executable inode. The local clonefile patch changes staging into actions, not that accounting.

Thus the measured excess is the executable sibling, not ignored environment substitution, temp accumulation or old version directories. The snapshot does not prove that every action directory is cleaned in every failure mode; ten active directories and 16 GB of work alone are not evidence of a leak. Work, temporary writes, delayed unlinks, APFS snapshots and old build trees still consume space and need independent headroom. `du` can count shared clone blocks more than once; use `df -k` for actual available space, including APFS quotas.

The corrected config uses 18 GB for content on rascal: 18 GB content + up to 18 GB variants + 4 GB transient reserve fits the unchanged 40 GB store envelope. Zakalwe keeps its smaller 25 GB envelope (10.5 + 10.5 + 4). Lower existing limits are preserved. Normal NativeLink startup/eviction handles the existing indexed data; do not manually delete live content or schedule blanket wipes.

## Owner-run rollout on each Mac

Start with rascal, then arbitrary, determinist, anaplian, skaffen and zakalwe. Pause new Buildkite jobs on the host and wait for its jobs and remote actions to finish before stopping the worker. For zakalwe, restore internal-disk headroom first: it had less than 1 GB free at inspection. Inspect and deliberately retire only owner-selected unused build/source trees or old rollback copies after confirming their paths and that no process uses them; this runbook does not authorize deleting any of them. Do not enable new work while the host remains below its reserve.

Use an absolute path to a checkout containing this change, on the host's internal disk. These commands preserve the host's addresses, data path, binary and other launchd settings. The renderer writes a candidate to a staging file; review it before the install. Do not redirect it over the input plist.

```sh
REPO=/absolute/path/to/mono/tools/remote-execution
PLIST="$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist"
STAGE=$(mktemp -d "$HOME/nativelink-budget.XXXXXX")
/usr/bin/python3 "$REPO/nativelink/worker_disk_budget.py" --plist "$PLIST" > "$STAGE/worker.plist"
plutil -lint "$STAGE/worker.plist"
diff -u "$PLIST" "$STAGE/worker.plist"
DATA=$(/usr/libexec/PlistBuddy -c 'Print :EnvironmentVariables:NL_WORKER_DATA' "$PLIST")
WORKER_HOME=$(/usr/libexec/PlistBuddy -c 'Print :EnvironmentVariables:NL_WORKER_HOME' "$PLIST")
df -k / "$DATA" /private/var/tmp/bazel_darwin_ci_output_base "$HOME/Library/Caches"
du -sk "$DATA"/store/* "$DATA/work" /private/var/tmp/bazel_darwin_ci_output_base "$HOME/Library/Caches"
```

`diff` exits 1 when the intended changes exist. Confirm the new content cap is 18000000000 (10500000000 on zakalwe), or a preserved lower cap, and slots are four or fewer. Confirm the running binary is the patched 1.8.6 from the version section of the README. Once drained, install the config and plist together; the new config intentionally fails startup if the content-cap variable is absent.

```sh
cp -p "$PLIST" "$STAGE/original.plist"
cp -p "$WORKER_HOME/worker-macos.json5" "$STAGE/original.json5"
launchctl bootout "gui/$(id -u)/com.brianduff.nativelink"
install -m 644 "$REPO/nativelink/worker-macos.json5" "$WORKER_HOME/worker-macos.json5"
install -m 644 "$STAGE/worker.plist" "$PLIST"
launchctl bootstrap "gui/$(id -u)" "$PLIST"
launchctl print "gui/$(id -u)/com.brianduff.nativelink"
tail -n 80 "$HOME/Library/Logs/nativelink/nativelink.log"
df -k / "$DATA"
du -sk "$DATA"/store/* "$DATA/work"
```

Verify connection to the hub and four offered slots in NativeLink Workers before resuming the host's agents. Observe content/variants, work and `df` through a normal four-job build burst and again after actions finish. Content and variants should each settle near or below their allowances; temporary writes should drain and completed action directories should disappear. If they do not, keep the host paused and preserve the directory sizes/logs for diagnosis rather than raising limits. The one-minute disk alert should remain clear on each active data/cache volume. Existing oversized stores may need time for normal eviction after restart; a single `du` during a write is not a hard-cap assertion.

If startup fails because of installation, keep the host drained, `launchctl bootout` the worker if it started, restore **both** files from `$STAGE`, then bootstrap again. That restores the old oversized accounting too: do not resume production until the corrected pair is installed and headroom verified. Keep the backups until verification is complete.

For a new Mac, first fill the template's path/name/address placeholders, then run this renderer against that plist before installing it. An unknown host is rejected until it has a reviewed budget in `worker_disk_budget.py` and the README. Copying the template directly is insufficient for zakalwe's smaller envelope.

## Owner-run monitoring rollout on headcrash

The existing Mac node_exporters already expose `node_filesystem_avail_bytes` and `node_filesystem_size_bytes`; no exporter restart is needed. The rules reuse the existing NativeLink folder, Prometheus datasource and receiver. This provisions alerts only, not an external notification destination.

```sh
REPO=/absolute/path/to/mono/tools/remote-execution
python3 "$REPO/grafana/preview-volume-alerts.py" "$REPO/grafana/alerting/nativelink-volumes.yaml" http://localhost:3000
sudo install -o root -g grafana -m 640 "$REPO/grafana/alerting/nativelink-volumes.yaml" /etc/grafana/provisioning/alerting/nativelink-volumes.yaml
sudo systemctl restart grafana-server.service
curl -fsS http://localhost:3000/api/health
curl -fsS http://localhost:3000/api/v1/provisioning/alert-rules
curl -fsS http://localhost:3000/api/prometheus/grafana/api/v1/rules
```

The preview uses Grafana's evaluator without saving rules or sending notifications: healthy space, both threshold boundaries, low absolute space, low percentage, zero space, failed scrape and missing filesystem metrics. Confirm the two disk rules appear after reload, and inspect each host/mount in Grafana. A warning on an already-full disk is expected; resolve the disk pressure, not the threshold. Missing metrics must alert rather than treating a healthy latency probe as proof of free space.
