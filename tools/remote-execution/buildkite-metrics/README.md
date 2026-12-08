# Buildkite metrics exporters

These are the sources for headcrash's two user services, run by `bduff` from `~/buildkite-metrics` (mode `0700`). `buildkite-builds-exporter.py` reads Buildkite builds once a minute and serves `127.0.0.1:9109/metrics`. Buildkite's upstream agent collector reads queues and agents every 30 seconds and serves `127.0.0.1:9110/metrics`. Both use Python's standard library or the self-contained upstream binary; no pip packages are needed.

The two Python files were copied verbatim from headcrash on 2026-12-08. Their SHA-256 hashes are:

| Source                         | SHA-256                                                            |
| ------------------------------ | ------------------------------------------------------------------ |
| `buildkite-builds-exporter.py` | `819b9de8b2c529cb51b26b5f29316c59c399fbc2f44b2a15c946c0dad76aa859` |
| `make-dashboard.py`            | `bb5a3f7e703845a159b28194366c243ab64ddd8ce5c0bbbf4826e10777e34e98` |

The collector is pinned in the root [`MODULE.bazel`](../../../MODULE.bazel) to [upstream v5.13.0](https://github.com/buildkite/buildkite-agent-metrics/releases/tag/v5.13.0), Linux amd64, SHA-256 `5a0d955b17982177c589ae884ce40c7e456e503164ac7d5326ec5274b1e290cf`. This matches both the release asset and headcrash's running binary. Bazel downloads and verifies it; the binary is not versioned. To upgrade, review an upstream release, update the URL and digest together, and test before explicitly reinstalling.

## Install and activate

This change does not deploy anything. The repo owner can run the installer later on headcrash (or a replacement Linux x86_64 host) as `bduff`, without `sudo`. The host needs Python 3, Bazel with access to the repo's configured dependencies, and a working systemd user session.

Provision the secrets outside the checkout first. Create `~/buildkite-metrics` with mode `0700` and put these two nonempty files there, owned by the service user with mode `0600`:

| File                | Source and permissions                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `api-token`         | A Buildkite [personal API access token](https://buildkite.com/user/api-access-tokens) allowed to read the `flunge` organization, with only `read_builds` and `read_pipelines` scopes. Store the token alone, with an optional trailing newline.                                                                                                                                                                                                                                           |
| `agent-metrics.env` | A systemd environment file assigning `BUILDKITE_AGENT_TOKEN` to an agent registration token from the organization's [Agents page](https://buildkite.com/organizations/-/agents). This is an agent token, not a REST API token with read scopes. A cluster registration token limits metrics to that cluster; use the existing organization/cluster coverage. See the [upstream token documentation](https://github.com/buildkite/buildkite-agent-metrics/blob/v5.13.0/README.md#running). |

The installer refuses missing, empty, or unreadable secret files before building or changing installed files. It never creates or prints secrets, never copies runtime `state.json`, and preserves existing secret files and state. On a fresh host the exporter creates its own state; historical deduplication state is not reconstructed from this repository.

Run from any directory, substituting the absolute path to the checkout:

```sh
python3 /absolute/path/to/mono/tools/remote-execution/buildkite-metrics/install.py
```

The installer runs `bazel build --remote_download_outputs=toplevel //tools/remote-execution/buildkite-metrics:collector` in that checkout. It installs both Python files and the pinned collector in `~/buildkite-metrics`, plus the two `.service` files in `~/.config/systemd/user`. Re-running replaces these files via rename, so a running collector's executable can be replaced. It does not start, stop, enable, or reload services.

When ready to activate the installed files, run as the service user:

```sh
systemctl --user daemon-reload
systemctl --user enable buildkite-builds-exporter.service buildkite-agent-metrics.service
systemctl --user restart buildkite-builds-exporter.service buildkite-agent-metrics.service
systemctl --user status buildkite-builds-exporter.service buildkite-agent-metrics.service
curl --fail http://127.0.0.1:9109/metrics
curl --fail http://127.0.0.1:9110/metrics
```

For a rebuilt host, an administrator must enable lingering (`sudo loginctl enable-linger bduff`) so these user services run without a login. Lingering is already enabled on headcrash. Keep the existing Prometheus `buildkite` and `buildkite-agents` scrape jobs; this installer does not publish Prometheus or Grafana configuration. Read the [Prometheus publication prerequisites](../prometheus/README.md) before enabling that separate publisher.

## Dashboard source

The existing [`../grafana/dashboards/buildkite-pipelines.json`](../grafana/dashboards/buildkite-pipelines.json) remains the single authoritative dashboard source. `make-dashboard.py` was not previously versioned and is preserved verbatim as a historical recovery source. Its 43-panel output predates the committed dashboard's 44th panel, “Agent and job activity”, and Queue selector. The current JSON includes those additions and shifts the later rows down eight grid units. Do not regenerate over the current JSON with this older script: that would remove those features.

To inspect the historical output on a host with Prometheus on loopback (the generator checks its queries before writing):

```sh
python3 /absolute/path/to/mono/tools/remote-execution/buildkite-metrics/make-dashboard.py /tmp/buildkite-pipelines.raw.json
```

Make future dashboard changes in the canonical JSON using the existing [Grafana editing and publication workflow](../grafana/README.md), not through the exporter installer or historical generator. There is no second committed JSON copy, and the old host-local JSON is not an additional publication source. The Bazel test verifies the generator's exact relationship to the current dashboard, including the newer panel, selector, and row positions.

## Validation

Run `bazel test //tools/remote-execution/buildkite-metrics:buildkite_metrics_test`. It imports the unmodified exporter without reading runtime files, making network requests, or starting threads/listeners; exercises installation with a fixture collector in a temporary home; verifies missing/empty secrets fail before any mutation, runtime files survive repeated installs, and unit paths resolve to installed files. It also generates the historical dashboard with query responses stubbed and checks the documented difference from the committed JSON. This verifies consistency, not live PromQL execution or authenticated scraping.
