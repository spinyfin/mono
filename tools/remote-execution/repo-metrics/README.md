# Repository code-line metrics

A daily collector on headcrash counts **code lines** (no comments, no blanks) in `spinyfin/mono`, `brianduff/flunge` and `brianduff/appoint`, and stores years of history in a tiny Prometheus of its own. Grafana's **Repositories** dashboard graphs each repository on its own scale.

Merging this directory changes nothing on the host. The existing Grafana publisher still publishes the original four dashboards while the host helper is old. Data appears only after the owner follows the install, backfill, and check steps below.

The collector, the tiny Prometheus, and the Grafana datasource are separate from the hub Prometheus (`127.0.0.1:9090`, 30-day retention, ~63k high-frequency series). Do not raise that instance's retention and do not scrape these gauges into it.

## Layout

Installed under `~/repo-metrics` (mode `0700`) as the service user, plus four systemd user units:

| Path                                    | Role                                                        |
| --------------------------------------- | ----------------------------------------------------------- |
| `~/repo-metrics/repo_metrics.py`        | `serve`, `collect`, `backfill`                              |
| `~/repo-metrics/count.py`               | Export a commit, apply exclusions, run pinned scc           |
| `~/repo-metrics/scc`                    | scc v4.1.0 (Linux x86_64), pinned in `MODULE.bazel`         |
| `~/repo-metrics/repos.json`             | Repositories, listen address, paths                         |
| `~/repo-metrics/keys/`                  | Read-only deploy keys for private repositories, mode `0600` |
| `~/repo-metrics/github_known_hosts`     | GitHub's published SSH host keys                            |
| `~/repo-metrics/prometheus.yml`         | Scrape `127.0.0.1:9113` every minute                        |
| `~/repo-metrics/prometheus-data/`       | Tiny Prometheus TSDB (10y, 2 GB cap)                        |
| `~/repo-metrics/state.json`             | Last successful counts served on `/metrics`                 |
| `~/repo-metrics/backfill-counts.json`   | Per-day counts cache (resume counting)                      |
| `~/repo-metrics/backfill-imported.json` | Days whose OpenMetrics blocks were loaded                   |

Units in `~/.config/systemd/user/`:

- `repo-metrics.service` — persistent `/metrics` on `127.0.0.1:9113`
- `repo-metrics-collect.service` — oneshot collect, nice 19, idle I/O, CPUWeight 1
- `repo-metrics-collect.timer` — 06:15 UTC (`OnCalendar=*-*-* 06:15:00 UTC`) plus up to 15 minutes jitter
- `repo-metrics-prometheus.service` — `/usr/local/bin/prometheus` on `127.0.0.1:9091`, `--storage.tsdb.retention.time=10y --storage.tsdb.retention.size=2GB --query.lookback-delta=48h` so daily backfill samples form a continuous line

A timer-only process would leave scrape gaps, so the exporter stays up and re-reads `state.json` on each scrape. Collect updates that snapshot. Failure for one repository keeps its last languages, commit, and counted-at, and sets `repo_code_up{repo}` to 0 so staleness is visible. Other repositories continue.

Gauges:

- `repo_code_lines{repo,language}` — scc `Code` (comments and blanks already dropped)
- `repo_code_counted_timestamp_seconds{repo}`
- `repo_code_commit_info{repo,commit}` `1`
- `repo_code_up{repo}` `0` or `1`

Adding a repository is a config change: the dashboard repeats over `label_values({__name__=~"repo_code_(lines|up)"}, repo)`.

## Counting

scc v4.1.0 is the counter. Do not add a hand-rolled line counter. Each count exports the commit with `git archive`, deletes excluded paths, then runs scc with gitignore disabled so only these rules apply.

| Rule                          | What it drops                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| scc `Code` field              | Comments and blank lines (they are never stored)                                                                                                                                                                                                                                                                                                                                                                                                             |
| Language filter in `count.py` | Data, prose, and config using scc v4.1.0 names: JSON (and JSON5/JSONC/JSONL/Jsonnet), YAML, TOML, XML, XML Schema, SVG, Markdown, MDX, ReStructuredText, AsciiDoc, Textile, Plain Text, CSV, License, gitignore, ignore, Docker ignore, INI, Properties File, HCL, Terraform, Jupyter, GraphQL, Patch, Systemd, Avro, Document Type Definition, Rich Text Format, CloudFormation (JSON/YAML)                                                                 |
| Default path patterns         | Lock files (`*.lock`, `Cargo.lock`, `MODULE.bazel.lock`, `package-lock.json`, `yarn.lock`, `pnpm-lock.yaml`, `poetry.lock`, `uv.lock`, `Gemfile.lock`, `composer.lock`, `Pipfile.lock`, `bun.lock`/`bun.lockb`, `flake.lock`, `go.sum`); directories named `testdata`, `fixtures`, `__snapshots__`, `transcripts`, `recorded`; `*.snap` and `*.transcript`. A pattern with a slash matches that path and everything below it (`vendor/`, `tools/generated`). |
| Today's `.gitattributes`      | Paths matching `linguist-generated` or `linguist-vendored` in the current branch tip, applied to every historical tree                                                                                                                                                                                                                                                                                                                                       |
| `exclude` in `repos.json`     | Extra path patterns per repository. The example drops `third_party` for `mono` (Bazel-vendored third-party trees)                                                                                                                                                                                                                                                                                                                                            |

Counted: programming languages including Python, Rust, Swift, Shell, SQL, Starlark/Bazel, HTML, and CSS. Tests count as code.

## Access to private repositories

`mono` is public HTTPS. `flunge` and `appoint` are private SSH. Use **one read-only deploy key per private repository**, stored outside the checkout.

The installer refuses to run if a configured key is missing, empty, or not mode `0600`. Collect and backfill check each repository on its own: a missing key marks that repository `repo_code_up 0`, keeps its last values, and continues with the others. They never print key bytes and never put credentials in URLs. Git uses `GIT_SSH_COMMAND` with `IdentitiesOnly=yes`, `UserKnownHostsFile` pointing at the pinned GitHub host keys, and `StrictHostKeyChecking=yes`.

Do not generate keys from this repository. On GitHub, as the owner of each private repository:

1. `ssh-keygen -t ed25519 -f /tmp/repo-metrics-flunge -C 'headcrash repo-metrics flunge' -N ''` (and the same for appoint). Keep the private files off this checkout.
2. Repository → Settings → Deploy keys → Add deploy key. Paste the **public** key. Do not grant write access.
3. On headcrash, as `bduff`:

```sh
mkdir -p -m 700 ~/repo-metrics/keys
install -m 600 /path/to/private-flunge ~/repo-metrics/keys/flunge
install -m 600 /path/to/private-appoint ~/repo-metrics/keys/appoint
rm -f /path/to/private-flunge /path/to/private-appoint
```

## Install (headcrash, as `bduff`, no sudo)

The host needs Python 3, Bazel, Git, the already-installed `/usr/local/bin/prometheus` and `promtool`, and a lingering systemd user session.

1. Place the two deploy keys as above. The installer creates `~/repo-metrics` and copies `repos.example.json` to `~/repo-metrics/repos.json` only when that file is missing, then refuses if a key is still missing.
2. From any directory, substituting the absolute path to a checkout of this change:

```sh
python3 /absolute/path/to/mono/tools/remote-execution/repo-metrics/install.py
```

The installer builds `//tools/remote-execution/repo-metrics:scc_linux_amd64_bin` with `--remote_download_outputs=toplevel`, then copies the Python files, scc, known_hosts, Prometheus config, and user units. It does not enable, start, or reload services, and it does not overwrite an existing `repos.json` or `state.json`.

3. Review `~/repo-metrics/repos.json`. Paths in `deploy_key` are relative to `~/repo-metrics`.

## Tiny Prometheus and Grafana datasource (once, root)

Reuse the installed Prometheus binary. Do not add this scrape job to `/etc/prometheus/prometheus.yml`.

```sh
sudo install -m 644 /absolute/path/to/mono/tools/remote-execution/grafana/provisioning/datasources/repo-metrics.yaml \
  /etc/grafana/provisioning/datasources/repo-metrics.yaml
sudo systemctl restart grafana-server.service
```

The file is a second Prometheus datasource with uid `repo-metrics` at `http://127.0.0.1:9091`. Grafana loads datasources at startup.

Reinstall the Grafana helper so it will accept the fifth dashboard. From a checkout of this change on headcrash, as root:

```sh
sudo install -d -m 755 /usr/local/libexec/nativelink-grafana
sudo install -m 755 /absolute/path/to/mono/tools/remote-execution/grafana/install.py \
  /usr/local/libexec/nativelink-grafana/install.py
sudo install -m 644 /absolute/path/to/mono/tools/remote-execution/grafana/validate.py \
  /usr/local/libexec/nativelink-grafana/validate.py
sudo install -m 644 /absolute/path/to/mono/tools/remote-execution/root_fs.py \
  /usr/local/libexec/nativelink-grafana/root_fs.py
```

Until that reinstall, `publish.sh` still publishes the original four dashboards (`validate.py --bundle`). An old helper rejecting the five-dashboard bundle is ignored; any other `--bundle-all` failure fails the job. After the reinstall, trigger a catch-up publish so Repositories is written:

```sh
bk build create -p mono -b main -e NATIVELINK_GRAFANA_PUBLISH=1
```

See [grafana/README.md](../grafana/README.md) for helper ownership and sudoers.

## Activate

```sh
systemctl --user daemon-reload
systemctl --user enable --now repo-metrics.service repo-metrics-prometheus.service repo-metrics-collect.timer
systemctl --user start repo-metrics-collect.service
```

Check:

```sh
systemctl --user status repo-metrics.service repo-metrics-prometheus.service repo-metrics-collect.timer
curl --fail http://127.0.0.1:9113/metrics
curl --fail http://127.0.0.1:9091/-/ready
```

`repo_code_up` is 1 for each repository that counted. A 0 with a still-present `repo_code_lines` series is a stale last-success snapshot.

## Backfill

One sample per UTC day: the last first-parent commit on `main` that day, counted with **today's** exclusion rules (current tip `.gitattributes`, language filter, path excludes, pinned scc). Days without a commit reuse the previous day's counts, stamped at 12:00 UTC, so the graph is an unbroken daily line. Backfill samples carry the same `job` and `instance` labels as the live scrape (`repo-metrics`, `127.0.0.1:9113`). Backfill persists each repository's cutoff timestamp in `backfill-imported.json` at its first successful load (the repository's `first_counted_at` from `state.json` if already collected, otherwise the backfill time) and omits days at or after that cutoff on later runs so backfills do not overlap scrapes.

Samples are written as OpenMetrics and loaded with `promtool tsdb create-blocks-from openmetrics --max-block-duration=8760h`. An exclusive lock and a pending-import manifest make an interrupted block move safe to retry.

The process nices itself to 19; run it under `systemd-run --user --scope` and `ionice -c 3` as below to match the collect unit's low CPU and I/O priority on the hub. Counting progress is `backfill-counts.json`, saved after the first commit and every 25 commits, including mid-loop (not only when the repository finishes). Import progress is `backfill-imported.json`, written only after blocks are in `prometheus-data`. Repeat is a no-op for days already imported at the same SHA. Do not delete `backfill-imported.json` unless you also empty `prometheus-data` (otherwise days look imported and blocks are missing). If you wipe `prometheus-data`, delete `backfill-imported.json` and run backfill again.

```sh
systemd-run --user --scope -p CPUWeight=1 -p IOWeight=1 \
  nice -n 19 ionice -c 3 \
  python3 ~/repo-metrics/repo_metrics.py --config ~/repo-metrics/repos.json backfill
curl -X POST http://127.0.0.1:9091/-/reload
systemctl --user start repo-metrics-collect.service
```

`--metrics-only` counts and records progress without calling promtool.

The collector prints `measured time per commit` (mean of per-repository averages) when it counts anything. The Bazel fixture (a handful of files) measured 0.02–0.08 s/commit. Five first-parent commits of public `spinyfin/mono`, counted on an Apple silicon Mac (arm64) with the same export, `third_party` exclude, today's `.gitattributes`, and pinned scc v4.1.0 path as production, measured **3.01–3.17 s/commit** (mean 3.08 s). That is wall time per commit, not a line count. Run backfill when the hub is idle if the printed rate is high.

After backfill, a range query `sum(last_over_time(repo_code_lines{repo="mono"}[2d]))` over the repository's lifetime should be one series: daily backfill samples plus later scrapes of the live exporter.

### Rebuild after a rule change

Changing exclusion patterns, `.gitattributes` policy, the language filter, or the pinned scc version invalidates cached and imported days. Old TSDB blocks still hold the previous values, so wipe history (including `state.json` so `first_counted_at` resets and the previously scraped period is backfilled too) and recount:

```sh
systemctl --user stop repo-metrics-prometheus.service
rm -rf ~/repo-metrics/prometheus-data \
       ~/repo-metrics/state.json \
       ~/repo-metrics/backfill-counts.json \
       ~/repo-metrics/backfill-imported.json \
       ~/repo-metrics/backfill-import-pending.json
systemctl --user start repo-metrics-prometheus.service
systemd-run --user --scope -p CPUWeight=1 -p IOWeight=1 \
  nice -n 19 ionice -c 3 \
  python3 ~/repo-metrics/repo_metrics.py --config ~/repo-metrics/repos.json backfill
curl -X POST http://127.0.0.1:9091/-/reload
systemctl --user start repo-metrics-collect.service
```

## Dashboard

`grafana/dashboards/repositories.json`, uid `repositories`, default range one year. One repeating row per `repo` label: a timeseries of `sum(last_over_time(repo_code_lines{repo=~"${repo}"}[2d]))` (own Y axis), current total, change over the selected range (the stat panel's `diff` reducer on that query), and a last-counted age (`time() - repo_code_counted_timestamp_seconds`) that turns orange after two days. Adding a repository to `repos.json` and collecting it is enough; do not edit the dashboard.

The dashboard is empty until the tiny Prometheus has samples **and** the helper has been reinstalled and a catch-up publish has written `repositories.json`.

## Removal

```sh
systemctl --user disable --now repo-metrics.service repo-metrics-prometheus.service repo-metrics-collect.timer repo-metrics-collect.service
rm -f ~/.config/systemd/user/repo-metrics.service \
      ~/.config/systemd/user/repo-metrics-collect.service \
      ~/.config/systemd/user/repo-metrics-collect.timer \
      ~/.config/systemd/user/repo-metrics-prometheus.service
systemctl --user daemon-reload
# Stops serving and deletes clones, TSDB, and keys. Copy keys off the host first if they should be kept.
rm -rf ~/repo-metrics
sudo rm -f /etc/grafana/provisioning/datasources/repo-metrics.yaml
sudo systemctl restart grafana-server.service
```

The dashboard JSON remains in the repo until a later change drops it from the helper's bundle. File provisioning does not delete extra files already on disk; remove `/etc/grafana/nativelink-dashboards/repositories.json` by hand if the dashboard should disappear.

## Validation

`bazel test //tools/remote-execution/repo-metrics:repo_metrics_test` counts a fixture repository (several languages, comments, blanks, generated, vendored, data files, `.gitignore`, notebook, properties, and patch), checks the whole language dictionary against scc's real names, one-repository key/timeout/tar failure, first run, no new commits, carried-forward idle days, interrupted and repeated backfill, mid-loop progress save, and a Prometheus scrape of the live exporter with the shipped job/instance labels that returns the expected total at every daily step through the backfill-to-live join. Tests never contact GitHub and never use private repository paths or line counts.

To screenshot the dashboard with a year of made-up data:

```sh
bazel run --remote_download_outputs=toplevel //tools/remote-execution/grafana:capture -- \
  --dashboard repositories --attach
```
