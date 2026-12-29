# NativeLink Grafana dashboards

The Buildkite exporter sources and manual installation instructions live in [`../buildkite-metrics`](../buildkite-metrics/README.md). Its `make-dashboard.py` is a verbatim historical snapshot that predates the Agent and job activity panel and Queue selector; keep editing this directory's `buildkite-pipelines.json` as the authoritative source.

These dashboards are the repo source of truth published onto headcrash: NativeLink Overview (`nativelink-overview.json`), NativeLink Workers (`nativelink-workers.json`), Buildkite Pipelines (`buildkite-pipelines.json`), Mac fseventsd (`mac-fseventsd.json`), and Repositories (`repositories.json`). The overview includes Hub health and Cache eviction rows, Hub restart / OOM-kill annotations, a Queue time panel (p50/p90/p99/mean and oldest queued action), and workers host-resource queries that aggregate `by (instance, platform)` (fleet panels) or `by (instance)` (hub panels) so other target labels do not split series. Repositories graphs code lines over time from a second Prometheus (`uid` `repo-metrics`, `127.0.0.1:9091`); see [repo-metrics/README.md](../repo-metrics/README.md). Dashboard UIDs, queries, panel IDs and positions are preserved. Dashboard-level `id` and `version` are omitted, object keys are sorted, and each panel has an explicit datasource. Text and row panels use Grafana's built-in datasource; NativeLink metric panels retain the host's Prometheus UID `PBFA97CFB590B2093`.

## Capturing screenshots

To see a dashboard change before it is published, render it locally:

```sh
bazel run --remote_download_outputs=toplevel //tools/remote-execution/grafana:capture -- \
  --dashboard nativelink-overview --panel "Queue time" --attach
```

The target starts Prometheus, Grafana and headless Chrome on loopback, loads synthetic data generated from the dashboard's own queries, writes PNGs, prints their paths and shuts everything down. All three programs are pinned, hashed Bazel downloads (`MODULE.bazel`); nothing is installed on the host and no live host is contacted. It runs on Apple silicon Macs only, and is tagged `manual` so wildcard builds skip it.

The numbers in a capture are invented. Use it to check layout, legends, units, thresholds and whether queries evaluate, not to report how the fleet is doing. Metric names, labels and value ranges are inferred from the queries, so a capture cannot show that a metric or label exists on the real hosts.

| Flag                    | Effect                                                                                                                                                                                                             |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `--dashboard NAME`      | A file in `dashboards/` (without `.json`), or the path of any dashboard JSON. Required.                                                                                                                            |
| `--panel WHICH`         | A panel id, title, unique part of a title, or a row title (every panel in the row). Repeatable. Without it the whole dashboard is captured. An unmatched name lists the panels. A repeated panel renders one host. |
| `--out-dir DIR`         | Where the PNGs go. The default is a new temporary directory.                                                                                                                                                       |
| `--var NAME=VALUE`      | Set a dashboard variable. Repeatable.                                                                                                                                                                              |
| `--range 6h`            | Show this time range instead of the dashboard's. At most `1y`, the extent of the synthetic data (sparse samples beyond 72h).                                                                                       |
| `--width`, `--theme`    | Width in pixels (default 1600) and `dark` or `light`.                                                                                                                                                              |
| `--fixtures FILE`       | Override the synthetic data, see below.                                                                                                                                                                            |
| `--attach`, `--caption` | Attach each PNG with `boss attach`, using `$BOSS_BIN`. The caption is the dashboard title, or `--caption`, followed by the panel title. `--caption` without `--attach` is an error.                                |

The command warns about panels whose queries return nothing and exits non-zero if a query fails. To force a state, such as a red stat or a label value a query matches on, pass `--fixtures`:

```json
{
  "labels": { "platform": ["linux"] },
  "metrics": {
    "nativelink_hub_up": { "value": 0 },
    "node_vmstat_oom_kill": { "rate": 0.01, "labels": { "instance": ["headcrash"] } }
  }
}
```

`labels` replaces the values a label takes on every metric. Per-machine labels (`host`, `instance`, `execution_worker_id`, `os`, `platform`) stay one series per machine, and overridden values are handed out across those series. Under `metrics`, `labels` does the same for one metric, `value` holds a gauge constant and `rate` sets how fast a counter rises per second.

## Publishing

The mono Buildkite pipeline selects publication after its build, test and check steps succeed on a webhook `main` build. `.buildkite/steps/nativelink_grafana_publish.py` compares the build commit with the newest commit on its first-parent history whose publish job reported success (the `buildkite/mono/publish-nativelink-grafana` commit status). If no publish is recorded, it falls back to the newest passed main build that recorded a no-change selection (`buildkite/mono/nativelink-grafana-skip`), once the selector's own `buildkite/mono/nativelink-grafana-selection` status shows it has run. A build whose publish was cancelled or failed has no skip watermark, so it is never treated as published. An unknown base publishes. This catches a change in any commit of a multi-commit push, not only the tip's first parent. The first build after this selector lands has no selector status, so it publishes once to establish the baseline; after that, changes under this directory or `tools/remote-execution/prometheus/` enqueue the publisher (`publish.sh` publishes both the Grafana dashboards and [the Prometheus config](../prometheus/README.md)). A decision to publish uploads `pipeline-force.yml` (no `if_changed`, so Buildkite's server-side filter cannot drop the step); a decision to skip uploads nothing. A missed publication is retried with `NATIVELINK_GRAFANA_PUBLISH=1`, which does not wait for those steps and does not start a Boss release (see Editing and rollback). The dedicated `nativelink-grafana` queue runs on headcrash; publications are serialized. Before writing, the publisher fetches `main` and rejects a stale checkout whose Grafana or Prometheus sources differ from current main. Retry the latest main build after a stale-build failure. See [Buildkite change filtering](https://buildkite.com/docs/pipelines/configure/dynamic-pipelines/if-changed).

We use file provisioning because headcrash already provisions these dashboards from disk. This needs no Grafana API token or general remote shell access. The root-owned installer accepts a bounded JSON bundle on stdin and has fixed destinations:

| Source                                | Destination                                                   | Ownership / mode          |
| ------------------------------------- | ------------------------------------------------------------- | ------------------------- |
| `dashboards/buildkite-pipelines.json` | `/etc/grafana/nativelink-dashboards/buildkite-pipelines.json` | `grafana:grafana`, `0644` |
| `dashboards/mac-fseventsd.json`       | `/etc/grafana/nativelink-dashboards/mac-fseventsd.json`       | `grafana:grafana`, `0644` |
| `dashboards/nativelink-overview.json` | `/etc/grafana/nativelink-dashboards/nativelink-overview.json` | `grafana:grafana`, `0644` |
| `dashboards/nativelink-workers.json`  | `/etc/grafana/nativelink-dashboards/nativelink-workers.json`  | `grafana:grafana`, `0644` |
| `dashboards/repositories.json`        | `/etc/grafana/nativelink-dashboards/repositories.json`        | `grafana:grafana`, `0644` |
| `provisioning/nativelink.yaml`        | `/etc/grafana/provisioning/dashboards/nativelink.yaml`        | `root:grafana`, `0644`    |

The new dashboard directory is `root:root`, `0755`. It is separate from `/var/lib/grafana/dashboards` so the provider cannot ingest unrelated files or old backups. The installer neither deletes nor rewrites the old files, other providers, or other dashboards. The committed helper accepts either the original four dashboard UIDs or those four plus `repositories`, plus the exact provider policy in `validate.py`. `publish.sh` always sends `--bundle` (four dashboards) so an old helper still publishes; `--bundle-all` is best-effort until the helper is reinstalled. The repo-metrics datasource is not in that bundle: copy `provisioning/datasources/repo-metrics.yaml` as root per [repo-metrics/README.md](../repo-metrics/README.md).

Files are replaced atomically, individually, after validating the whole bundle. Identical dashboard files retain their modification times. A partial write failure fails the job; retry reconciles the complete bundle. A provider change restarts `grafana-server.service` once to load provisioning, briefly interrupting Grafana, and leaves a retry marker if restart fails. Normal dashboard-only changes need no restart: Grafana polls every 30 seconds. `allowUiUpdates: false` prevents saving divergent UI changes. See [Grafana provisioning](https://grafana.com/docs/grafana/latest/administration/provisioning/).

## One-time enablement on headcrash

**Publishing is inactive until a host administrator installs the helper and enables the dedicated queue.** Publishing never runs from a developer laptop: `publish.sh` runs only in a main-branch Buildkite job on the `nativelink-grafana` queue on headcrash. Bootstrap only the publisher machinery on headcrash; the first successful main Buildkite job installs the dashboards and provider.

1. Create a dedicated unprivileged account, `nativelink-publisher`, with a Buildkite agent tagged `queue=nativelink-grafana`. Restrict that queue through Buildkite to the mono pipeline's trusted main publications; do not run PR builds or general jobs on it. It needs Python 3, Bash, Git, the agent binary, read access to the mono repository, and network access for Git/Buildkite. No Grafana token or SSH credential is needed. The agents uploading the pipeline need Buildkite agent 3.103.0 or newer for the explicit change-filter flags.
2. From a reviewed mono checkout **on headcrash**, install `install.py` (`0755`), `validate.py` (`0644`), and `../root_fs.py` (`0644`) into `/usr/local/libexec/nativelink-grafana/`:

   ```sh
   sudo install -d -m 755 /usr/local/libexec/nativelink-grafana
   sudo install -m 755 tools/remote-execution/grafana/install.py \
     /usr/local/libexec/nativelink-grafana/install.py
   sudo install -m 644 tools/remote-execution/grafana/validate.py \
     /usr/local/libexec/nativelink-grafana/validate.py
   sudo install -m 644 tools/remote-execution/root_fs.py \
     /usr/local/libexec/nativelink-grafana/root_fs.py
   ```

   The directory and its ancestors must be root-owned and not writable by the publishing account. Set the directory to `0755`, all owned by `root:root`. The helper's isolated Python shebang ignores caller-supplied Python environment settings. Updates to these trusted helper files require the host administrator to review and reinstall them; the pipeline cannot upgrade its own privilege boundary. After this reinstall, trigger a catch-up publish so Repositories is written:

   ```sh
   bk build create -p mono -b main -e NATIVELINK_GRAFANA_PUBLISH=1
   ```

3. Confirm `/etc/grafana`, `/etc/grafana/provisioning`, and `/etc/grafana/provisioning/dashboards` are root-owned and not group/world writable. The installer checks all ancestor directories and refuses symlinked destinations. The `grafana` account and `/usr/bin/systemctl` must exist.
4. Use `visudo` to install exactly this sudoers rule (the empty argument string forbids arguments):

   ```sudoers
   nativelink-publisher ALL=(root) NOPASSWD: /usr/local/libexec/nativelink-grafana/install.py ""
   ```

   Grant no sudo access to shells, Python interpreters, `install`, `cp`, `chown`, or `systemctl` themselves. The helper alone writes the provisioned dashboards plus the provider, its lock/retry marker, and restarts/checks the one Grafana service. It imports only its adjacent root-owned `validate.py` and `root_fs.py`. After a helper reinstall it accepts four or five dashboards.

5. Also install the Prometheus helper (`/usr/local/libexec/nativelink-prometheus/{install.py,validate.py,root_fs.py}`) and its sudoers rule per [the Prometheus README](../prometheus/README.md#one-time-enablement-on-headcrash). Until that helper exists, `publish.sh` publishes dashboards and skips Prometheus with a message on stderr. Dashboard publication does not wait for the Prometheus helper. Prometheus config is not published until the helper is installed.

6. Run the mono main build containing this change through Buildkite. Confirm the publication log succeeds and the NativeLink dashboard UIDs load in Grafana's NativeLink folder after 30 seconds. Repositories appears only after the helper is reinstalled and `--bundle-all` succeeds. Confirm the Queue time panel has five series and a UI save is rejected. The initial restart is intentional; no other service is restarted.
7. After confirming all four UIDs load from `/etc/grafana/nativelink-dashboards`, archive or remove the old copies (`/var/lib/grafana/dashboards/{buildkite-pipelines,mac-fseventsd,nativelink-overview,nativelink-workers}.json` and `/etc/grafana/nativelink-overview.json.upstream`) so stale hand-edited files do not remain on disk, and confirm no other file provider under `/etc/grafana/provisioning/dashboards/` scans `/var/lib/grafana/dashboards` (which would cause duplicate-UID conflicts).

## Editing and rollback

Edit the dashboard in Grafana, then export its JSON without saving over the provisioned dashboard. Export for the same Grafana instance, not for external sharing (which substitutes datasource placeholders). Normalize, validate, and format the export:

```sh
python3 tools/remote-execution/grafana/validate.py --normalize nativelink-overview.json < export.json
bin/checkleft fix
```

The `--normalize` target name must be one of `nativelink-overview.json`, `nativelink-workers.json`, `buildkite-pipelines.json`, `mac-fseventsd.json`, or `repositories.json`. `validate.py --normalize` strips dashboard-level `id`/`version`/`iteration` and `pluginVersion`, adds the built-in `-- Grafana --` datasource to any `row` or `text` panels that omit one, drops target datasources that duplicate the panel datasource, removes empty Grafana-export noise, sorts keys recursively, validates the dashboard, and writes the target file in this directory; `bin/checkleft fix` applies the repo's JSON formatting (`oxfmt`) so `bin/checkleft run` passes. Do not edit files on headcrash.

Screenshot the changed panels with [the capture target](#capturing-screenshots). Run `bazel build --remote_download_outputs=minimal //tools/remote-execution/grafana:grafana_test`, `bazel test --remote_download_outputs=minimal //tools/remote-execution/grafana:grafana_test`, and `bin/checkleft run`. Validation parses all committed dashboards, fails if any still contains `id`, `version` or `iteration` or differs from its normalised form, checks unique panel IDs (including collapsed rows), grid bounds/non-overlap and datasources, and enforces publication scope (four-dashboard or five-dashboard bundles). Tests also exercise repeated publishing, failure/retry behavior, preservation of unrelated files and CI guards without touching a live host.

Commit, open a PR, and merge to `main`; Buildkite publishes after `bazel-build-test`, `mac-app-build` and `checks` succeed on a webhook `main` build. If that build is cancelled, skipped, or fails before publication, create a catch-up `main` build that does not start a Boss release and does not wait for those three verification steps:

```sh
bk build create -p mono -b main -e NATIVELINK_GRAFANA_PUBLISH=1
```

Catch-up uploads `pipeline-force.yml` (no `if_changed`) and runs `publish.sh` on the `nativelink-grafana` queue. `boss-release-decide` is skipped while that variable is set. To roll back, restore the last good dashboard contents in a new PR and merge it. Do not rerun an old build to roll back: the stale-source guard deliberately rejects it. The new main build publishes the restored content; Grafana ignores export version numbers for file provisioning. Roll back publisher code through a reviewed host-admin reinstall if the privileged helper itself needs reverting.
