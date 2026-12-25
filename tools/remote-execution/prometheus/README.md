# NativeLink Prometheus config and node_exporter setup

`prometheus.yml` is the versioned `/etc/prometheus/prometheus.yml` for `headcrash`, covering Prometheus self-scraping, NativeLink OTLP metrics (`nativelink`), hub admin pool metrics (`nativelink-pool`), per-host `node_exporter` targets (`node` for the static fleet, `node-ephemeral` for Spot workers), Mac volume probes (`nativelink-volume` on port 9111), the Mac fseventsd exporter (`fseventsd` on port 9112), and the Buildkite exporters on this host (`buildkite` on port 9109, `buildkite-agents` on port 9110). The validator checks the Mac and Linux targets against `../nativelink/release/hosts.json` and checks that both Mac exporter jobs use the same addresses as `node`. `grafana/dashboards/buildkite-pipelines.json` reads those Buildkite jobs; they are required in `validate.py` so a config without them fails before publish.

## Publishing

`tools/remote-execution/grafana/publish.sh` publishes `prometheus.yml` in the same Buildkite step as the Grafana dashboards whenever `tools/remote-execution/prometheus/**` or `tools/remote-execution/grafana/**` changes on `main`.

The root-owned helper `install.py` validates the incoming config with both `validate.py` and `/usr/local/bin/promtool check config` on a temporary file, and confirms `systemctl show -p CanReload --value prometheus.service` is `yes`, before touching `/etc/prometheus/prometheus.yml`. If validation or the reloadability check fails, it aborts without modifying the live config. When the config changes, it replaces `/etc/prometheus/prometheus.yml` atomically, applies it with `systemctl reload prometheus.service` (never `restart`), and polls `http://127.0.0.1:9090/metrics` until `prometheus_config_last_reload_successful` is `1` and `prometheus_config_last_reload_success_timestamp_seconds` advances.

### One-time enablement on headcrash

**Until a host administrator imports any unversioned live jobs and installs the Prometheus helper and sudoers rule on `headcrash`, `publish.sh` publishes Grafana dashboards and skips Prometheus with a message on stderr. Prometheus config is not published until these steps are done:**

1. **Diff the live `/etc/prometheus/prometheus.yml` on `headcrash` against `tools/remote-execution/prometheus/prometheus.yml` and version any missing live jobs first.** The `buildkite` and `buildkite-agents` scrape jobs used by `grafana/dashboards/buildkite-pipelines.json` are already in this file (loopback ports 9109 and 9110), listed in `REQUIRED_JOBS` in `validate.py`, and covered by the dashboard-job test. Copy any other live jobs still present only on `headcrash` into `prometheus.yml` (and into `REQUIRED_JOBS`) and merge that change to `main` **before** enabling the helper below. Publishing without the Buildkite jobs previously replaced the live config, stopped scraping those exporters, and blanked the Buildkite Pipelines dashboard; validation now fails if they are missing.
2. From a reviewed `mono` checkout on `headcrash`, install `install.py` (`0755`), `validate.py` (`0644`), and `../root_fs.py` (`0644`) into `/usr/local/libexec/nativelink-prometheus/`, owned by `root:root` in a `0755` `root:root` directory. Also install `../nativelink/release/hosts.json` there as `hosts.json` (`0644`, `root:root`), and refresh it from the same reviewed checkout whenever the inventory changes; validation fails closed if it is missing.
3. Confirm `/etc/prometheus` is `root:root` and not group/world writable, `/usr/local/bin/promtool` exists, and `systemctl show -p CanReload --value prometheus.service` returns `yes` (if not, define `ExecReload=/bin/kill -HUP $MAINPID` in `prometheus.service` and run `systemctl daemon-reload`).
4. Add this rule via `visudo` (empty argument string forbids arguments):

   ```sudoers
   nativelink-publisher ALL=(root) NOPASSWD: /usr/local/libexec/nativelink-prometheus/install.py ""
   ```

## Adding a worker host to monitoring (end to end)

1. **Install and start `node_exporter` on the host** (never bind to `0.0.0.0`):
   - **macOS worker:** run `bash tools/remote-execution/node_exporter/setup-macos.sh`. It installs `node_exporter` via Homebrew, removes Homebrew's `sh.brew.node_exporter` service, and installs `~/Library/LaunchAgents/com.brianduff.node_exporter.plist` (`KeepAlive=true`, `ThrottleInterval=10`), which runs `run-macos.sh` to bind `<tailscale-ip>:9100` and retry every 10s if Tailscale is not yet up at login.
   - **Ubuntu worker:** run `bash tools/remote-execution/node_exporter/setup-ubuntu.sh --mode worker` (or `--mode hub` on `headcrash` to bind `127.0.0.1:9100`). In worker mode, it reports filesystems mounted under `/mnt` (the Ubuntu package excludes them by default) and installs `/etc/systemd/system/prometheus-node-exporter.service.d/tailscale.conf` (`After=tailscaled.service`, `Wants=tailscaled.service`, `StartLimitIntervalSec=0`, `Restart=always`, `RestartSec=10`) so the unit waits for Tailscale and keeps retrying if the Tailscale IP is not yet assigned at boot.
2. **Verify the exporter is listening only on the expected IP:**

   ```sh
   curl -fsS "http://$(tailscale ip -4 | head -n1):9100/metrics" | head -n 5
   ```

3. **Register the host in `tools/remote-execution/prometheus/prometheus.yml`:** add a `static_configs` entry under the `node` job with its Tailscale IPv4 on port `9100` and labels (`instance`, `platform`, `pool`, plus `worker_id` for macOS workers). For a macOS worker, add the same Tailscale IPv4 to `nativelink-volume` (`:9111`) and `fseventsd` (`:9112`) with `labels: { instance: <name> }` in the same change. `validate.py` requires the Mac and Linux hosts to match `../nativelink/release/hosts.json` exactly and the Mac exporter addresses to match the `node` job.
4. **Validate locally and open a PR:**

   ```sh
   bazel test --remote_download_outputs=minimal //tools/remote-execution/prometheus:prometheus_test
   bin/checkleft run
   ```

   Merge to `main`; Buildkite validates with `promtool check config` and reloads Prometheus on `headcrash`. Confirm the new target shows `UP` in Prometheus (`http://127.0.0.1:9090/targets` on `headcrash`). Also confirm it appears on the `NativeLink Workers` Grafana dashboard; its host-resource panels select `job="node"`.

## Spot workers

Register each `ephemeral_hosts` entry from `../nativelink/release/hosts.json` in the separate `node-ephemeral` job with target `<name>:9100` and labels `job: node`, `instance: <name>`, `platform: linux`, `worker_id: <name>`, `pool: linux`, and `tier: spot`. Validation rejects missing or extra hosts, incorrect targets, and label drift. Keep these VMs out of the static `hosts` list and static `node` job so an offline Spot worker cannot block fleet rollouts.

The `job: node` label makes existing NativeLink Workers host panels include a running Spot worker. A stopped VM has `up=0` by design. Current host-down alerting selects `platform="macos"`; any future host-down rule must exclude `tier="spot"`. On hosts without swap, `Swap used` stays blank (it filters on `SwapTotal > 0`), while `Paging out to swap` reads zero (no swap filter).

## Migrating the 6 existing macOS hosts off `sh.brew.node_exporter`

Homebrew's `sh.brew.node_exporter` plist sets `KeepAlive` to `false`, so `node_exporter` stays down if Tailscale is not ready when the LaunchAgent loads at login. Run `bash tools/remote-execution/node_exporter/setup-macos.sh` on each existing macOS worker (`anaplian`, `arbitrary`, `determinist`, `rascal`, `skaffen`, `zakalwe`). The script is idempotent: it stops and boots out `sh.brew.node_exporter`, removes `~/Library/LaunchAgents/sh.brew.node_exporter.plist`, and bootstraps `com.brianduff.node_exporter`.

Verify on each host:

```sh
launchctl print "gui/$(id -u)/com.brianduff.node_exporter" | grep -E 'state =|pid ='
lsof -nP -iTCP:9100 -sTCP:LISTEN
```

## Migrating empiricist, diziet and zoologist off the user-unit exporter

Those Linux workers previously ran `node-exporter.service` as a user unit on `<tailscale-ip>:9100`. Disable that before `setup-ubuntu.sh --mode worker`, or the new system unit cannot bind the port and crash-loops (`Restart=always` / `StartLimitIntervalSec=0`):

```sh
systemctl --user disable --now node-exporter.service
bash tools/remote-execution/node_exporter/setup-ubuntu.sh --mode worker
```

`setup-ubuntu.sh` refuses to start if port 9100 is already taken by something other than `prometheus-node-exporter.service`.
