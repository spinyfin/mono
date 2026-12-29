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
- `repo-metrics-collect.timer` — 06:15 UTC plus up to 15 minutes jitter
- `repo-metrics-prometheus.service` — `/usr/local/bin/prometheus` on `127.0.0.1:9091`, `--storage.tsdb.retention.time=10y --storage.tsdb.retention.size=2GB --query.lookback-delta=48h` so daily backfill samples form a continuous line

A timer-only process would leave scrape gaps, so the exporter stays up and re-reads `state.json` on each scrape. Collect updates that snapshot. Failure for one repository keeps its last languages, commit, and counted-at, and sets `repo_code_up{repo}` to 0 so staleness is visible. Other repositories continue.

Gauges:

- `repo_code_lines{repo,language}` — scc `Code` (comments and blanks already dropped)
- `repo_code_counted_timestamp_seconds{repo}`
- `repo_code_commit_info{repo,commit}` `1`
- `repo_code_up{repo}` `0` or `1`

Adding a repository is a config change: the dashboard repeats over `label_values(repo_code_lines, repo)`.

## Counting

scc v4.1.0 is the counter. Do not add a hand-rolled line counter. Each count exports the commit with `git archive`, deletes excluded paths, then runs scc with gitignore disabled so only these rules apply.

| Rule                            | What it drops                                                                                                                                                                                                                                                                                                                                              |
| ------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| scc `Code` field                | Comments and blank lines (they are never stored)                                                                                                                                                                                                                                                                                                           |
| Language filter in `count.py`   | Data, prose, and config: JSON (and JSON5/JSONC/JSONL/Jsonnet), YAML, TOML, XML, SVG, Markdown, ReStructuredText, AsciiDoc, Text, CSV/TSV, License, gitignore, INI, Properties, HCL, Jupyter notebooks, GraphQL                                                                                                                                             |
| Default path patterns           | Lock files (`*.lock`, `Cargo.lock`, `MODULE.bazel.lock`, `package-lock.json`, `yarn.lock`, `pnpm-lock.yaml`, `poetry.lock`, `uv.lock`, `Gemfile.lock`, `composer.lock`, `Pipfile.lock`, `bun.lock`/`bun.lockb`, `flake.lock`, `go.sum`); directories named `testdata`, `fixtures`, `__snapshots__`, `transcripts`, `recorded`; `*.snap` and `*.transcript` |
| `.gitattributes` at that commit | Paths with `linguist-generated` or `linguist-vendored` set or true                                                                                                                                                                                                                                                                                         |
| `exclude` in `repos.json`       | Extra path patterns per repository. The example drops `third_party` for `mono` (Bazel-vendored third-party trees)                                                                                                                                                                                                                                          |

Counted: programming languages including Python, Rust, Swift, Shell, SQL, Starlark/Bazel, HTML, and CSS. Tests count as code.

## Access to private repositories

`mono` is public HTTPS. `flunge` and `appoint` are private SSH. Use **one read-only deploy key per private repository**, stored outside the checkout.

The installer and collector refuse to run if a configured key is missing, empty, or not mode `0600`. They never print key bytes and never put credentials in URLs. Git uses `GIT_SSH_COMMAND` with `IdentitiesOnly=yes`, `UserKnownHostsFile` pointing at the pinned GitHub host keys, and `StrictHostKeyChecking=yes`.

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

Reinstall the Grafana helper so it will accept the fifth dashboard (see [grafana/README.md](../grafana/README.md)). Until that reinstall, `publish.sh` still publishes the original four dashboards (`validate.py --bundle`) and treats `--bundle-all` as best-effort: an old helper rejects the five-dashboard bundle without writing.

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

One sample per UTC day: the last first-parent commit on `main` that day, counted with **today's** exclusion rules, written as OpenMetrics, loaded with `promtool tsdb create-blocks-from openmetrics --max-block-duration=8760h`.

The process nices itself to 19. Counting progress is `backfill-counts.json` (saved after each batch, including on interrupt). Import progress is `backfill-imported.json`, written only after promtool succeeds. Repeat is a no-op for days already imported at the same SHA. Do not delete `backfill-imported.json` unless you also empty `prometheus-data` (otherwise days look imported and blocks are missing). If you wipe `prometheus-data`, delete `backfill-imported.json` and run backfill again.

```sh
python3 ~/repo-metrics/repo_metrics.py --config ~/repo-metrics/repos.json backfill
curl -X POST http://127.0.0.1:9091/-/reload
```

`--metrics-only` counts and records progress without calling promtool.

The collector prints `measured time per commit` (mean of per-repository averages) when it counts anything. The Bazel fixture (a handful of files) measured 0.02–0.08 s/commit. On a large tree expect several seconds. Run backfill when the hub is idle if the printed rate is high.

After backfill, a range query `sum(repo_code_lines{repo="mono"})` over the repository's lifetime should be one series: daily backfill samples plus later scrapes of the live exporter.

## Dashboard

`grafana/dashboards/repositories.json`, uid `repositories`, default range one year. One repeating row per `repo` label: a timeseries of `sum(repo_code_lines{repo=~"${repo}"})` (own Y axis), current total, and change over the selected range (`delta`). Adding a repository to `repos.json` and collecting it is enough; do not edit the dashboard.

The dashboard is empty until the tiny Prometheus has samples **and** the helper has been reinstalled so `publish.sh --bundle-all` writes `repositories.json`.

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

`bazel test //tools/remote-execution/repo-metrics:repo_metrics_test` counts a fixture repository (several languages, comments, blanks, generated, vendored, and data files), checks exact code-line totals, one-repository failure, first run, no new commits, interrupted and repeated backfill, and a Prometheus range query that returns backfilled plus live samples as one series. Tests never contact GitHub and never use private repository paths or line counts.

To screenshot the dashboard with a year of made-up data:

```sh
bazel run --remote_download_outputs=toplevel //tools/remote-execution/grafana:capture -- \
  --dashboard repositories --attach
```
