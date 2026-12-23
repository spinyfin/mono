# Azure D16ads v5 to NativeLink hub connectivity and upload readiness

- **Date:** 2026-12-22
- **Scope:** Connectivity, security, and home-uplink capacity readiness for one, then two Azure `Standard_D16ads_v5` Linux x86_64 test-only workers reaching the local on-premises NativeLink hub (`headcrash`).
- **Method:** Repository trace of NativeLink hub, release, worker, sandbox, and Prometheus configurations, capacity quantification from the 2026-12-22 00:01–13:03 CET test-offload simulation, and hub-site public upload, Ashburn RTT, and Tailscale UDP network-check measurements recorded on 2026-12-23.
- **Live validation status:** On 2026-12-23, hub-site measurements under normal load against a nearby public speed-test endpoint recorded `260 Mbps` upload with 1 connection, about `520 Mbps` with 4, and about `340 Mbps` with 8 (`3` of `45` uploads timed out), about `49 ms` round-trip time to Ashburn, and working UDP in Tailscale's network check. No `headcrash` shell or Azure VM probes were run; `headcrash` `tailscaled` daemon/key-expiry state and the real end-to-end Tailscale path to an Azure VM remain **unverified** and must be measured on the first VM before it takes work.

Offloading Linux test execution from on-premises hosts to one, then two Azure `Standard_D16ads_v5` workers shifts input-staging traffic onto the home WAN uplink serving `headcrash`. Because NativeLink's client and worker ports run cleartext HTTP/2 gRPC with no application-layer authentication, both transport security and uplink saturation must be gated before any cloud worker registers.

## Verdict

Connecting one, then two Azure `Standard_D16ads_v5` test workers to the local NativeLink hub is **architecturally feasible over direct per-VM Tailscale WireGuard peering**, provided all traffic stays off the public internet and rollout proceeds behind a staged one-worker canary. Readiness is currently **blocked on two unverified infrastructure prerequisites** and **three repository/configuration prerequisites**:

- **Unverified infrastructure prerequisite 1 — `headcrash` on Tailscale:** Tailscale's network check from the hub's site on 2026-12-23 reported working UDP, and repository runbooks reference a Tailscale DNS record (`rbe.dubh.org` -> `100.125.86.125`), while `prometheus.yml` scrapes `headcrash` over `127.0.0.1` rather than a `100.64.0.0/10` address. Whether `tailscaled` is currently installed, active, direct-UDP peered to Azure (not DERP-relayed), and key-expiry-disabled on `headcrash` remains **unverified**.
- **Unverified infrastructure prerequisite 2 — End-to-end Tailscale upload path to Azure (hub-site upload measured 2026-12-23):** Hub-site upload tests on 2026-12-23 under normal load against a nearby public speed-test endpoint measured **260 Mbps** with 1 connection, **about 520 Mbps** with 4 connections, and **about 340 Mbps** with 8 connections (**3 of 45 uploads timed out**), with **about 49 ms** round-trip time to Ashburn. Those site rates exceed the Dec 22 simulation's busy 20-minute burst at 50% test offload to two 450 GiB worker caches (**155.19 Mbps cold** / `21.68 GiB` or **88.55 Mbps warm** / `12.37 GiB`, requiring roughly **127–255 Mbps** of raw uplink under a 70% RBE budget before unknown five-minute spikes or zstd wire compression), **but** they did not measure the real Tailscale WireGuard path to an Azure VM, and the 8-connection timeout regression signals potential queue saturation or shaping under higher concurrency. The first Azure VM must repeat the upload and under-load RTT check over Tailscale before taking work; five-minute test-only burst peaks and any ISP monthly transfer cap also remain unverified.
- **Repository prerequisite 1 — Test-only routing deployment:** `MAIN_SCHEDULER` currently routes every `OSFamily=linux` action (compiles, links, and tests alike) to every Linux worker. Adopting and deploying [spinyfin/nativelink PR #6](https://github.com/spinyfin/nativelink/pull/6)'s opt-in `TestRunner`-only `spot_spillover` scheduler policy (with `quarantine_on_connect: true`) is required before an Azure Spot worker connects so non-test actions never land on cloud Spot hosts.
- **Repository prerequisite 2 — Linux worker HTTP/2 keepalive parity and BDP sensitivity:** `headcrash-worker/worker.json5` omits the `http2_keepalive_interval_s: 10` and `http2_keepalive_timeout_s: 20` settings present in `worker-macos.json5` (leaving NativeLink's 50 s dead-connection window above the hub's 30 s `worker_timeout_s`), while the hub's 65,535-byte per-stream HTTP/2 receive window bounds single-stream worker-to-hub output uploads by round-trip time (`26.2 Mbps` at `20 ms` RTT; **`~10.7 Mbps` at the measured `~49 ms` Ashburn RTT**; `5.2 Mbps` at `100 ms` RTT).
- **Repository prerequisite 3 — Fleet rollout isolation and local NVMe cache sizing:** Enrolling an ephemeral or preemptible Azure Spot VM in `release/hosts.json` couples all fleet worker rollouts to that VM being online (`controller.py` `fleet_ready` fails closed if any listed host is offline), so Spot workers must stay outside `release/hosts.json` and `NL_HEALTH_EXPECTED_WORKERS` (matching [PR #5381](https://github.com/spinyfin/mono/pull/5381)) until static-fleet checks partition `worker_tier=spot`. In addition, a 450 GiB `eviction_policy.max_bytes` cap on `Standard_D16ads_v5`'s ~600 GiB local ephemeral NVMe will overflow an `ext4` filesystem because NativeLink's `<content_path>.exec` `0o555` copies are uncounted on non-reflink filesystems.

---

## 1. Repository-Traced Architecture and Port Matrix

Tracing [tools/remote-execution/README.md](../../../remote-execution/README.md), [nativelink/release/hub.json](../../../remote-execution/nativelink/release/hub.json), [nativelink/hub.json5](../../../remote-execution/nativelink/hub.json5), [nativelink/nativelink-macos-hub.service](../../../remote-execution/nativelink/nativelink-macos-hub.service), [nativelink/headcrash-worker/worker.json5](../../../remote-execution/nativelink/headcrash-worker/worker.json5), [nativelink/release/config.py](../../../remote-execution/nativelink/release/config.py), [nativelink/release/hosts.json](../../../remote-execution/nativelink/release/hosts.json), [nativelink/release/controller.py](../../../remote-execution/nativelink/release/controller.py), [nativelink/release/health.py](../../../remote-execution/nativelink/release/health.py), and [prometheus/prometheus.yml](../../../remote-execution/prometheus/prometheus.yml) establishes the exact endpoints, listeners, protocols, trust boundaries, and connection directions.

### Hub listeners and transport (`release/hub.json` + `hub.json5`)

`release/hub.json` renders `/home/bduff/nativelink-macos-hub/hub.env` for `nativelink-macos-hub.service` (a system unit running as `User=bduff` on `headcrash` with `OOMScoreAdjust=-900`, `MemoryLow=8G`, `MemorySwapMax=0`). `hub.json5` defines three HTTP/2 servers and no worker processes:

1. **`public` (`NL_HUB_CLIENT_LISTEN` = `0.0.0.0:50051`):**
   - **Services:** `cas` (`CAS_MAIN_STORE`), `ac` (`AC_MAIN_STORE`), `bytestream` (`CAS_MAIN_STORE`), `execution` (`MAIN_SCHEDULER`, `execute_stream_heartbeat_s: 30`), `capabilities` (`remote_cache_compression: true`), and `health` (`GET /status`).
   - **Transport & flow control:** Cleartext HTTP/2 (`listener.http.socket_address`, URI scheme `grpc://`), no TLS. Configured per [compressed-upload-flow-control.md](https://github.com/spinyfin/mono/blob/9e75adbddc37dfe68982351e7a0eeead36c23b85/tools/remote-execution/nativelink/patches/compressed-upload-flow-control.md) to a static **65,535-byte per-stream receive window**, **32 MiB connection receive window**, and **200 max concurrent streams** so 4-slot per-partition zstd staging backpressure cannot deadlock connection credit.
   - **CAS storage & wire compression:** `CAS_MAIN_STORE` partitions by uncompressed digest size at `1048576` bytes (1 MiB) into `cas_small` (`300 GB` cap) and `cas_large` (`3.4 TB` cap) on `/mnt/cache/nativelink`, storing zstd frames at rest (`compression_level: 3`, `max_compressed_upload_size: "512MiB"`, `max_recompression_size: 0`) and serving complete compressed reads without re-encoding. `AC_MAIN_STORE` (`20 GB` cap) wraps `ac-content` in `completeness_checking`.
   - **Auth:** **None.** `hub.json5` explicitly notes: _"No authentication: anything that can reach this port can use it."_
2. **`worker_api` (`NL_HUB_WORKER_LISTEN` = `0.0.0.0:50061`):**
   - **Services:** `worker_api` (`MAIN_SCHEDULER`).
   - **Transport & auth:** Cleartext HTTP/2 (`grpc://`), no TLS, no bearer token or mTLS. Any host able to open TCP `50061` can register as a worker, advertise arbitrary `platform_properties`, claim queued actions, fetch their inputs from `:50051`, and upload results to `SHARED_AC` / `SHARED_CAS`.
3. **`admin` (`NL_HUB_ADMIN_LISTEN` = `127.0.0.1:50071`):**
   - **Bind invariant:** Loopback-only (`127.0.0.1:50071`), enforced at config render time by `config.py::_validate_listen(..., loopback_only=True)` and verified by `tests/config_test.sh`.
   - **Services:** `admin` (`/admin/scheduler/MAIN_SCHEDULER/workers`, `/demand`, `/set_drain_worker/<id>/<0|1>`) and `health` (`/status`). Consumed locally on `headcrash` by `hub-health.sh` and `worker-slots-exporter.py` (`127.0.0.1:9108`), and forwarded transiently over SSH loopback during worker rollouts.

### Generated Linux worker configuration (`release/config.py` + `headcrash-worker/worker.json5`)

For every `linux-x86_64` entry in `release/hosts.json`, `config.py::render` transforms `nativelink/headcrash-worker/worker.json5` by substituting five host fields (`data`, `name`, `slots`, `store_cap`, `hub_host`, and `remote_cache_compression`) and emitting a `systemd` user-unit drop-in (`~/.config/systemd/user/nativelink-worker.service.d/90-release.conf`):

- **Store endpoints:**
  - `SHARED_CAS`: `grpc://<hub_host>:50051` (`store_type: "cas"`, `instance_name: ""`, `experimental_remote_cache_compression: true` for off-hub Linux workers; `false` only on `headcrash` loopback). Blobs $\ge 64\text{ KiB}$ transfer zstd-compressed.
  - `SHARED_AC`: `grpc://<hub_host>:50051` (`store_type: "ac"`, `instance_name: ""`).
  - `WORKER_FAST_SLOW_STORE`: `fast_direction: "get"` with `fast.filesystem` at `<data>/content` and `<data>/tmp` (`eviction_policy.max_bytes: <store_cap>`) fronting `slow: SHARED_CAS`.
- **Worker registration & execution:**
  - `workers[0].local.name`: `"<host>-"` (prefixes the hub-assigned worker ID).
  - `worker_api_endpoint.uri`: `"grpc://<hub_host>:50061"`.
  - `work_directory`: `"<data>/work"` (must share a filesystem with `<data>/content` because plain action inputs are hardlinked from the local fast store into the action root).
  - `upload_action_result.ac_store`: `"SHARED_AC"`.
  - `entrypoint`: `"/home/bduff/nativelink/action-sandbox.sh"` (hardcoded to `/home/bduff` in the template; byte-identical copy of [tools/test-sandbox/linux_remote_action_sandbox.sh](../../../test-sandbox/linux_remote_action_sandbox.sh)) with `additional_environment: { NL_ACTION_DIRECTORY: "action_directory" }`.
  - `max_inflight_tasks: <slots>` and `platform_properties`: `cpu_count: ["<slots>"]`, `OSFamily: ["linux"]`, `"worker-host": ["<host>"]`.

### Endpoint names across the current fleet

| Endpoint name  | Current resolution mechanism                                                                                                                                                                      | Repository consumers                                                                                                                                                                                   | Suitability for Azure workers                                                                                                                                     |
| :------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `127.0.0.1`    | Host loopback on `headcrash`                                                                                                                                                                      | `headcrash` local Linux worker (`hosts.json`), `NL_HUB_ADMIN_LISTEN` (`:50071`), Prometheus/Grafana/OTel local scrapes, and `controller.py` reverse SSH tunnels (`127.0.0.1:19781`, `127.0.0.1:19782`) | Loopback tunnels only during SSH deploy; not usable for remote `hub_host`.                                                                                        |
| `rbe.local`    | Link-local mDNS published on the office wired LAN (`192.168.4.0/22`) by `headcrash`'s `rbe-alias.service` ([ci-worker-runbook.md](../../../remote-execution/runbooks/ci-worker-runbook.md) E4/E7) | `hub_host` for all 12 off-hub LAN workers in `hosts.json` (8 Macs + `empiricist`, `zoologist`, `diziet`, `ethicsgradient`), and Linux Buildkite agents' `CI_BAZEL_REMOTE_EXECUTOR`                     | **Does not resolve over Azure VNet or L3 Tailscale** (mDNS multicast is link-local, and Ubuntu `libnss-mdns` short-circuits `.local` lookups before unicast DNS). |
| `rbe.dubh.org` | Unicast DNS `A` record documented in `ci-worker-runbook.md` E4/E7/I3 as `headcrash`'s Tailscale IPv4 (`100.125.86.125`, **live state unverified**)                                                | macOS Buildkite agents (`CI_BAZEL_REMOTE_EXECUTOR="grpc://rbe.dubh.org:50051"`) and developer Mac `~/.bazelrc` `dev-remote-endpoint` configs                                                           | **Recommended `hub_host`** (or MagicDNS `<headcrash>.<tailnet>.ts.net`) once verified to resolve solely to `headcrash`'s `100.64.0.0/10` Tailscale IP.            |

### Traffic direction and required private ports

```mermaid
flowchart LR
  subgraph Azure["Azure VNet (No Public Inbound Ports)"]
    W["Azure D16ads v5 Worker (User: bduff)"]
    NE["node_exporter (:9100 on Tailscale IP)"]
    SB["sandbox-status.py (:9787 on Tailscale IP)"]
    SSHD["sshd (:22 on Tailscale IP)"]
  end

  subgraph Home["On-Premises Network (headcrash + CI Fleet)"]
    PUB["Hub public (:50051 CAS / AC / ByteStream)"]
    WAPI["Hub worker_api (:50061 Scheduler)"]
    ADM["Hub admin (127.0.0.1:50071 Loopback Only)"]
    CTRL["nativelink-publisher controller.py"]
    PROM["Prometheus (127.0.0.1:9090)"]
    BK["Linux Buildkite Agents (drift gate)"]
  end

  GH["raw.githubusercontent.com (:443 HTTPS)"]

  W -->|"1. Outbound gRPC HTTP/2 (register, keepalives, dispatches)"| WAPI
  W -->|"2. Outbound gRPC HTTP/2 (fetch inputs = HOME UPLOAD; push outputs = HOME DOWNLOAD)"| PUB
  CTRL -->|"3. Outbound SSH :22 (deploy + -R 127.0.0.1:19781->50071, 19782->50051)"| SSHD
  SSHD -.->|"Reverse tunnel inside SSH"| ADM
  SSHD -.->|"Reverse tunnel inside SSH"| PUB
  PROM -->|"4. Outbound HTTP scrape :9100 (15s)"| NE
  BK -.->|"5. Optional HTTP GET :9787/sandbox (when drift gate enabled)"| SB
  W -->|"6. Outbound HTTPS :443 (5m sandbox-sync.py)"| GH
```

Note the distinction between **TCP connection direction** and **bulk byte direction**: the worker initiates both REAPI TCP connections outbound to `headcrash`, so the Azure VM needs zero inbound firewall rules for NativeLink itself, while bulk test-input `ByteStream.Read` responses flow **from `headcrash` to Azure (home WAN upload / egress)**.

| Flow                         | Initiator -> Listener                                                  | Bind address on listener                                       | Port / Protocol                                                  | Auth & encryption in repo                                             | Purpose and dominant byte direction                                                                                                                                                                  |
| :--------------------------- | :--------------------------------------------------------------------- | :------------------------------------------------------------- | :--------------------------------------------------------------- | :-------------------------------------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Worker scheduler stream      | Azure worker (`bduff`) -> `headcrash` `worker_api`                     | `0.0.0.0:50061`                                                | `TCP 50061` (`grpc://` HTTP/2)                                   | None in NativeLink; **must ride WireGuard (`tailscale0`)**            | Worker registration, 2.5 s keepalives, action dispatches, kill notices. Low bandwidth, latency/jitter sensitive (`worker_timeout_s: 30`).                                                            |
| Worker CAS & AC transfers    | Azure worker (`bduff`) -> `headcrash` `public`                         | `0.0.0.0:50051`                                                | `TCP 50051` (`grpc://` HTTP/2, zstd blobs $\ge 64\text{ KiB}$)   | None in NativeLink; **must ride WireGuard (`tailscale0`)**            | `FindMissingBlobs`, `GetTree`, `ByteStream.Read` (**home WAN upload** of test binaries/runfiles), `ByteStream.Write` & `UpdateActionResult` (home WAN download of test logs/XML/undeclared outputs). |
| Hub admin API                | `headcrash` local scripts / SSH reverse forward -> `headcrash` `admin` | `127.0.0.1:50071`                                              | `TCP 50071` (HTTP/1.1 & HTTP/2)                                  | Host loopback boundary                                                | Worker inventory, queue demand, drain control (`hub-health.sh`, `worker-slots-exporter.py`, `controller.py`). Never exposed on LAN or tailnet.                                                       |
| Release deploy & REAPI probe | `headcrash` (`nativelink-publisher`) -> Azure worker `sshd`            | `<worker-tailscale-ip>:22` (recommended)                       | `TCP 22` (SSH ed25519, strict `known_hosts`)                     | `NATIVELINK_DEPLOY_SSH_KEY` + `NATIVELINK_DEPLOY_KNOWN_HOSTS`         | Stages `linux-x86_64.tar.gz` and opens `-R 127.0.0.1:19781:127.0.0.1:50071` and `-R 127.0.0.1:19782:127.0.0.1:50051` for `install.py` drain and `release-probe`.                                     |
| Host metrics scrape          | `headcrash` Prometheus -> Azure worker `node_exporter`                 | `<worker-tailscale-ip>:9100` (`setup-ubuntu.sh --mode worker`) | `TCP 9100` (HTTP)                                                | None in HTTP; **WireGuard + Tailscale ACL**                           | 15 s CPU, memory, disk, swap, and network counter scrapes (`prometheus/validate.py` requires `100.64.0.0/10`).                                                                                       |
| Sandbox drift reporter       | Linux Buildkite agents -> Azure worker `sandbox-status.py`             | `<worker-tailscale-ip>:9787` (`NL_SANDBOX_STATUS_BIND`)        | `TCP 9787` (HTTP `GET /sandbox`)                                 | Unauthenticated read-only SHA-256 JSON; **WireGuard + Tailscale ACL** | Pre-build hash check of `~/nativelink/action-sandbox.sh` once `CI_LINUX_SANDBOX_STATUS_URLS` is enabled (unset fleet-wide as of 2026-12-09).                                                         |
| Beszel host agent (optional) | `zakalwe` Beszel hub -> Azure worker `beszel-agent`                    | `<worker-tailscale-ip>:45876`                                  | `TCP 45876` (SSH/TCP)                                            | Beszel public-key auth over **WireGuard**                             | Optional secondary host telemetry ([ci-worker-runbook.md](../../../remote-execution/runbooks/ci-worker-runbook.md) K8/K9).                                                                           |
| WireGuard direct peer        | Azure worker `tailscaled` <-> Home NAT / `headcrash` `tailscaled`      | `0.0.0.0:41641` (`tailscaled`)                                 | `UDP 41641` (+ outbound `UDP 3478` STUN, `TCP 443` control/DERP) | WireGuard noise/node keys                                             | Encrypted peer-to-peer data plane avoiding DERP TCP relays.                                                                                                                                          |
| Sandbox sync & OS updates    | Azure worker -> GitHub / Ubuntu mirrors                                | Outbound only                                                  | `TCP 443` (HTTPS)                                                | TLS / APT GPG keyrings                                                | `nativelink-sandbox-sync.timer` (5 min fetch of `main` `linux_remote_action_sandbox.sh` from `raw.githubusercontent.com`) and unattended security upgrades.                                          |

### Four repo-traced transport and lifecycle findings for WAN cloud workers

1. **Missing HTTP/2 keepalive tuning in Linux `worker.json5`:** [nativelink/worker-macos.json5](../../../remote-execution/nativelink/worker-macos.json5) explicitly sets `timeout: 5`, `http2_keepalive_interval_s: 10`, and `http2_keepalive_timeout_s: 20` on `worker_api_endpoint` so a Mac worker detects a silently dropped connection in `30 s` (`<= hub worker_timeout_s: 30`), and `tests/config_test.sh` enforces that arithmetic on `worker-macos.json5`. By contrast, [nativelink/headcrash-worker/worker.json5](../../../remote-execution/nativelink/headcrash-worker/worker.json5) (the template `release/config.py` uses for every Linux worker) omits all three fields. NativeLink's upstream HTTP/2 keepalive defaults (`30 s` interval + `20 s` timeout = `50 s`) leave a WAN Linux worker running actions for up to 20 seconds after the hub has already evicted it at 30 seconds and re-queued its actions elsewhere.
2. **Single-stream worker-to-hub upload ceiling from the 65,535-byte HTTP/2 stream window:** The hub's `compressed-upload-flow-control` change sets its HTTP/2 per-stream receive window to `65,535` bytes (with adaptive windowing rejected) to prevent connection-window starvation across 200 concurrent streams. While hub-to-worker downloads (`ByteStream.Read` of test inputs) use the worker client's default tonic/hyper receive window, **worker-to-hub uploads** (`ByteStream.Write` of test logs, coverage, or large `TEST_UNDECLARED_OUTPUTS_DIR` archives such as timeout stack captures) are bounded on a single stream to `65,535 B / RTT`: `26.21 Mbps` (`3.28 MB/s`) at `20 ms` RTT, `13.11 Mbps` (`1.64 MB/s`) at `40 ms` RTT, **`10.70 Mbps` (`1.34 MB/s`) at the measured `~49 ms` Ashburn RTT**, and `5.24 Mbps` (`0.66 MB/s`) at `100 ms` RTT (a `200 MiB` single-blob upload takes `~157 s` at `49 ms` RTT or `320 s` at `100 ms` RTT against the `600 s` worker `max_upload_timeout_s`). Choosing the lowest-RTT Azure region to the home hub (such as Ashburn at `~49 ms`, well below the `60 ms` hard stop) and preventing DERP fallback directly protects output uploads.
3. **Rigid fleet Coupling in `release/hosts.json`, `controller.py`, and `hub.json`:**
   - Once a worker is added to `release/hosts.json`, `controller.py::fleet_ready` checks every listed host over SSH and in `MAIN_SCHEDULER` **before draining any worker on any release**, failing the entire automatic fleet rollout if any single host is offline, stopped, or evicted.
   - `hub.json` sets `expected_workers` (`13` today -> `NL_HEALTH_EXPECTED_WORKERS`), and `hub-health.sh` + Grafana's `nl-hub-workers-below-normal` rule alert whenever connected workers fall below that integer.
   - Furthermore, `hub.json5` sets `max_worker_loss_retries: 6` specifically on the assumption that _"No worker here is preemptible."_ Azure Spot VMs (or stopped/deallocated on-demand VMs) violate both invariants unless Azure workers either run non-Spot 24/7 while in `hosts.json` or are managed outside the rigid all-hosts-online gate.
4. **Test-only routing and `Standard_D16ads_v5` local NVMe `content.exec` doubling:**
   - Today `.ci.bazelrc` (`build:ci-remote-linux`) tags all Linux actions `OSFamily=linux`, and `MAIN_SCHEDULER` matches `OSFamily: "exact"`. Registering an Azure Linux worker declaring `OSFamily: linux` against the current hub configuration would immediately send it Rust/C++ compiles and links as well as tests. Under [spinyfin/nativelink PR #6](https://github.com/spinyfin/nativelink/pull/6), the hub derives `spot_eligible=1` strictly for Linux `TestRunner` actions from Bazel `RequestMetadata` (and quarantined Spot hosts admit only host-pinned Linux `TestRunner` probes; non-test compiles pinned to a Spot host can never be scheduled).
   - `Standard_D16ads_v5` provides 16 vCPUs, 64 GiB RAM (supporting ~16–20 test slots under the `ci-worker-runbook.md` J14 RAM rule `MemoryHigh = 2 * slots`), and ~600 GiB of **ephemeral** local NVMe storage (wiped on VM stop/deallocate/redeploy, resetting the cache to cold). On Linux `ext4`, NativeLink stages executable inputs by copying `0o555` variants into `<content_path>.exec` via `std::fs::copy` ([stale-entry-recovery.patch](https://github.com/spinyfin/mono/blob/9e75adbddc37dfe68982351e7a0eeead36c23b85/tools/remote-execution/nativelink/patches/stale-entry-recovery.patch)), which is **not counted** against `eviction_policy.max_bytes` ([.buildkite/linux-agents-runbook.md](../../../../.buildkite/linux-agents-runbook.md), "Store size"). Setting `max_bytes = 450 GiB` on a 600 GiB `ext4` disk will exhaust disk space once `content.exec`, `work/`, and `tmp/` populate; realizing an effective 450 GiB cache requires either a Copy-on-Write reflink filesystem (`xfs -m reflink=1`, verified that `std::fs::copy` shares blocks) or a $\ge 1\text{ TiB}$ disk (or capping `ext4` `max_bytes` to ~240–250 GiB at the cost of higher cache-eviction upload demand).

---

## 2. Network, DNS, and Security Design Assessment

### Direct Tailscale on each Azure VM vs. Tailscale subnet routing

| Criterion                                   | Direct `tailscaled` on each Azure VM (Recommended)                                                                                                                                                | Tailscale Subnet Router (Office LAN or Azure VNet Gateway)                                                                                                             |
| :------------------------------------------ | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Compatibility with `prometheus/validate.py` | **Passes unmodified.** Each Azure worker receives a `100.64.0.0/10` Tailscale IPv4, satisfying `validate.py` (`TAILSCALE_NET = 100.64.0.0/10`) and `node_exporter/setup-ubuntu.sh --mode worker`. | **Fails `validate.py`** if Prometheus scrapes Azure VNet RFC1918 addresses (`10.x.x.x` / `172.16.x.x`), requiring validator changes and custom routing on `headcrash`. |
| NAT traversal and throughput                | Direct end-to-end kernel WireGuard (`UDP 41641`) between each Azure VM and `headcrash` with no intermediate forwarding box.                                                                       | Extra hop through a subnet router VM/host; potential hair-pinning and CPU/NIC bottleneck on the office router node during 100+ Mbps bursts.                            |
| Blast radius / least privilege              | Per-node Tailscale ACL tag (`tag:azure-rbe-worker`) restricts Azure VMs solely to `headcrash:50051,50061` with zero route to `192.168.4.0/22`.                                                    | Advertising `192.168.4.0/22` exposes the entire office subnet (Mac workers, workstations, management interfaces) at L3 unless duplicated firewall rules block it.      |
| `.local` mDNS behavior                      | Neither carries link-local multicast mDNS (`224.0.0.251:5353`); solved cleanly via per-host `hub_host` in `hosts.json`.                                                                           | Does **not** solve `rbe.local` either: mDNS is link-local multicast and does not traverse L3 routed subnets.                                                           |
| Operational single points of failure        | Independent daemon per worker; losing one worker affects only that worker.                                                                                                                        | Subnet router failure or reboot drops every Azure worker simultaneously (`worker_timeout_s: 30` mass eviction).                                                        |

**Decision:** Run **`tailscaled` directly as a system service on each Azure `Standard_D16ads_v5` VM** (joined with a tagged auth key and key expiry disabled), peered directly with `tailscaled` on `headcrash`. Do not advertise `192.168.4.0/22` to Azure workers via a subnet router.

### DNS strategy for `rbe.local` vs. per-host `hub_host`

`rbe.local` is an Avahi mDNS alias (`rbe-alias.service`) on the `192.168.4.0/22` office broadcast domain. Over an L3 WireGuard tunnel from Azure:

1. Multicast UDP `5353` is not forwarded across `tailscale0`.
2. On Ubuntu 26.04 with `libnss-mdns` installed, `/etc/nsswitch.conf` evaluates `hosts: files mdns4_minimal [NOTFOUND=return] resolve ...`, meaning any `.local` query not present in `/etc/hosts` returns `NOTFOUND` immediately before ever consulting `systemd-resolved` or Tailscale MagicDNS.
3. Upstream static-musl NativeLink binaries ignore NSS completely; mono's `build-worker.sh` links Ubuntu 26.04 `glibc` so standard `getaddrinfo` (`files` and `resolve`) works.

Crucially, `release/config.py` **does not hardcode `rbe.local`**: `hosts.json` defines `hub_host` per worker (validated against `[a-zA-Z0-9._-]+`; `headcrash` itself uses `"127.0.0.1"`). Two options exist for Azure workers:

- **Option A (Recommended) — Set `"hub_host": "rbe.dubh.org"` (or `headcrash`'s MagicDNS FQDN `<headcrash>.<tailnet>.ts.net`) in `hosts.json`:** Uses standard unicast DNS / MagicDNS with zero `.local` RFC 6762 ambiguity and zero unmanaged per-host `/etc/hosts` state. Matches macOS CI (`CI_BAZEL_REMOTE_EXECUTOR="grpc://rbe.dubh.org:50051"`). Requires verifying before rollout that `rbe.dubh.org` resolves exclusively to `headcrash`'s `100.64.0.0/10` Tailscale IPv4 from Azure and never to a public WAN IP.
- **Option B (Fallback only if literal `rbe.local` uniformity is desired) — Static `/etc/hosts` entry (`<headcrash-tailscale-ipv4> rbe.local`):** Works because `files` precedes `mdns4_minimal` in `nsswitch.conf` and mono's worker binary links `glibc`, but introduces silent host-config drift if `headcrash`'s Tailscale IP ever changes. Do not install `avahi-daemon` on Azure VMs (unnecessary UDP `5353` listener in cloud VNets).

### Least-privilege posture for cloud test workers

1. **Tagged Tailscale identity (`tag:azure-rbe-worker`), never user-owned login:** Authenticate Azure VMs with a pre-authorized, single-purpose tagged Tailscale key (key expiry disabled). Tagged nodes cannot act as the repo owner's personal identity on the tailnet. Enforce directional Tailscale ACLs:
   - `tag:azure-rbe-worker` -> `headcrash`: allow **only** `tcp:50051` and `tcp:50061` (deny `tcp:22`, `tcp:3000`, `tcp:9090`, `tcp:9108`, and all other ports).
   - `tag:azure-rbe-worker` -> all other tailnet nodes (developer laptops, macOS workers, office Linux hosts, `zakalwe`): **deny all**.
   - `headcrash` -> `tag:azure-rbe-worker`: allow `tcp:22` (`nativelink-publisher` deploys) and `tcp:9100` (Prometheus `node_exporter`).
   - Office Linux Buildkite agents -> `tag:azure-rbe-worker`: allow `tcp:9787` (`sandbox-status.py`) **only when** `CI_LINUX_SANDBOX_STATUS_URLS` is enabled; `zakalwe` -> `tag:azure-rbe-worker` `tcp:45876` **only if** Beszel is installed.
   - Disable Tailscale SSH (`--ssh=false`) on Azure workers so `sshd` uses explicit `ed25519` keys and `PermitListen` restrictions without OS/Tailscale auth ambiguity.
2. **Zero public inbound rules in Azure NSG + interface-scoped `ufw`:**
   - Azure Network Security Group (NSG): **deny all inbound internet traffic (`0.0.0.0/0` and `::/0`)**, including TCP `22` (unlike on-prem `ci-worker-runbook.md` C18's `ufw allow OpenSSH` on LAN interfaces, cloud VMs face continuous internet SSH scanning if port 22 is open on a public IP).
   - Host `ufw`: default `deny incoming`, allowing `22/tcp`, `9100/tcp`, and (if used) `9787/tcp` / `45876/tcp` **only via `in on tailscale0`**, plus `41641/udp` for direct WireGuard peering if using an instance public IP / NAT traversal.
   - Outbound Azure NSG: allow `UDP 41641` and `UDP 3478` (WireGuard + STUN), `TCP 443` (Tailscale control/DERP, `raw.githubusercontent.com` for `sandbox-sync.py`, Ubuntu security repos), and DNS (`53` to Azure `168.63.129.16`).
3. **Zero CI, GitHub, or Azure cloud credentials on the VM:**
   - Test-only NativeLink workers do **not** run `buildkite-agent`. Do **not** provision Buildkite agent tokens, GitHub SSH keys, `gh` CLI tokens, `az` service principals, or `NATIVELINK_DEPLOY_SSH_KEY` private keys on Azure workers.
   - Attach **no Azure Managed Identity** to the VM, and block non-root access to the Azure Instance Metadata Service (`169.254.169.254`, e.g. `ufw deny out to 169.254.169.254` or `iptables -m owner ! --uid-owner 0 -d 169.254.169.254 -j REJECT`): while default test actions run inside `bwrap --unshare-net`, tests tagged `requires-network` (`MONO_TEST_ALLOW_NETWORK=1`) inherit the host network namespace and could otherwise query IMDS.
4. **Mandatory `bwrap` sandbox and SSH reverse-forward scoping:**
   - Enable `kernel.apparmor_restrict_unprivileged_userns = 0` (`/etc/sysctl.d/60-bazel-linux-sandbox.conf`) and verify `action-sandbox.sh` (`bwrap --ro-bind / /`, empty `/home` and `/run`, `--unshare-pid`, `--unshare-net` by default) **before** starting `nativelink-worker.service`.
   - Restrict `bduff` in `/etc/ssh/sshd_config.d/00-nativelink-forward.conf` to `PasswordAuthentication no`, `KbdInteractiveAuthentication no`, `AllowTcpForwarding remote`, and `PermitListen 127.0.0.1:19781 127.0.0.1:19782`.
   - _Security nuance in `controller.py`:_ `controller.py` opens `-R 127.0.0.1:19781:127.0.0.1:50071` during `preflight` (before draining the worker) as well as during `deploy`. Because a concurrent `requires-network` test action shares the worker's host `127.0.0.1` loopback, keeping `preflight` brief and never holding an idle manual `-R 19781` tunnel open on a cloud worker prevents untrusted network-enabled tests from reaching the hub's admin port on worker loopback.

### Keeping Admin (`:50071`) and CAS/Scheduler (`:50051`, `:50061`) off the public internet

Because `release/hub.json` binds `client_listen` to `0.0.0.0:50051` and `worker_listen` to `0.0.0.0:50061` (so one listener serves `127.0.0.1`, the `192.168.4.0/22` office LAN, and `tailscale0` simultaneously) with **zero authentication and zero TLS**, public reachability of either port would grant anyone on the internet full read/write access to cached binaries and arbitrary remote command execution across connected workers:

1. **Zero home-router port forwards, DMZ, UPnP, or IPv6 pinholes:** Never forward `50051`, `50061`, `50071`, `3000` (note `headcrash`'s Grafana drop-in sets `GF_AUTH_ANONYMOUS_ENABLED=true` with `Viewer` role!), `9090`, or `9108` on the home router. Disable router UPnP/NAT-PMP or verify no dynamic mappings exist, and verify the home router's IPv6 firewall blocks inbound unsolicited connections to `headcrash`'s global IPv6 addresses (wildcard `0.0.0.0` in NativeLink is IPv4, while dual-stack services like SSH or Grafana must not leak over global IPv6).
2. **Never enable Tailscale Funnel on `headcrash`:** Tailscale Serve/Funnel must remain disabled (`tailscale funnel status` empty) so tailnet listeners are never proxied onto public `*.ts.net` HTTPS endpoints.
3. **Host firewall allowlist on `headcrash` (`ufw` / `nftables`):** Explicitly restrict inbound `50051/tcp` and `50061/tcp` on `headcrash` to **only** `lo` (`127.0.0.0/8`), the office wired subnet (`192.168.4.0/22`), and `tailscale0` (`100.64.0.0/10`), with default `deny incoming` on all other interfaces and addresses.
4. **Preserve `admin_listen = 127.0.0.1:50071`:** Never rebind `:50071` to `0.0.0.0` or a Tailscale IP; `controller.py`'s ephemeral SSH loopback forward (`127.0.0.1:19781`) already supports remote worker draining without network exposure.

---

## 3. Home Upload Capacity Quantification and Upload Budgeting

Hub-site upload measurements recorded on 2026-12-23 establish a site uplink baseline against a nearby public endpoint, while end-to-end throughput over Tailscale to an Azure VM remains to be measured on the first VM. All workload demand figures below are derived strictly from the supplied Dec 22, 2026 (`00:01–13:03 CET` = `13 h 02 min` = `782 min` = `46,920 s`; `23,804` tests, mean `1,826.4 tests/h` or `30.44 tests/min`) simulation against **two 450 GiB worker caches**, using standard networking units (`1 GB = 10^9 B`, `1 GiB = 2^30 B = 1,073,741,824 B`, `1 Mbps = 10^6 bits/s`).

### Observed hub-site upload, Ashburn RTT, and Tailscale UDP check (2026-12-23)

Measurements taken from the hub's site on **2026-12-23** under normal load against a nearby public speed-test endpoint observed:

| Measurement                    | Observed result (2026-12-23, normal site load) | Operational implication                                                                                                                                             |
| :----------------------------- | :--------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| **Upload — 1 connection**      | **260 Mbps**                                   | Clears the 20-minute 50% warm burst (`88.55 Mbps`, `126.5 Mbps` @ 70% cap) and cold burst (`155.19 Mbps`, `221.7 Mbps` @ 70% cap) on a single TCP flow.             |
| **Upload — 4 connections**     | **~520 Mbps**                                  | Roughly doubles single-flow throughput; comfortably clears all simulated `20/30/50%` cold and warm burst tiers (`255 Mbps` @ 70% cap with +15% framing overhead).   |
| **Upload — 8 connections**     | **~340 Mbps** (**3 of 45 uploads timed out**)  | `-35%` regression vs. 4 connections with a `6.7%` upload timeout rate, indicating upstream queue saturation, shaper/policer contention, or endpoint fan-out limits. |
| **Round-trip time to Ashburn** | **~49 ms**                                     | Within the `< 60 ms` direct-RTT ceiling; bounds single-stream worker-to-hub HTTP/2 uploads (`65,535 B` window) to `~10.7 Mbps` (`~1.34 MB/s`).                      |
| **Tailscale network check**    | **Working UDP**                                | Confirms outbound UDP traversal from the hub's site is functional for direct WireGuard peering rather than forced TCP DERP relay.                                   |

**Measurement limit:** This check ran against a nearby public speed-test endpoint and **did not measure the real path to an Azure VM over Tailscale** (end-to-end WireGuard encapsulation and `1280 B` MTU overhead, ISP transit/peering toward Azure Ashburn at `~49 ms` RTT, under-load RTT inflation, or concurrent `headcrash` gRPC ByteStream fan-out). **The first Azure Spot VM must repeat the upload and RTT measurement over the live Tailscale path to `headcrash` before taking work**, paying specific attention to whether multi-stream transfers trigger timeouts or RTT spikes similar to the 8-connection test.

### Exclusions and unknowns in the simulation inputs

- **Excludes wire compression:** Off-hub Linux workers set `experimental_remote_cache_compression: true`, and `CAS_MAIN_STORE` serves zstd frames for blobs $\ge 64\text{ KiB}$ directly from disk. Note that CI verification binaries already pass `-Cstrip=symbols` (`build:ci-strip` in [.ci.bazelrc](../../../../.ci.bazelrc)), which strips the highly compressible Rust symbol tables (`40–50%` smaller binaries beforehand) and leaves denser machine code whose live zstd wire ratio on this test set is **unmeasured** (treat compression as unverified upside until measured on `tailscale0`, not planning credit).
- **Excludes protocol, framing, and tunnel overhead:** WireGuard (`tailscale0`, `1280 B` default MTU) + IPv4/UDP + TCP/HTTP2/gRPC headers + `FindMissingBlobs` / `GetTree` / `WorkerApi` control traffic add roughly `7–12%` wire overhead above raw blob sizes.
- **Excludes unrecorded logs and non-Azure WAN upload:** Concurrent developer Mac `dev-remote` uploads/downloads over Tailscale, any remote CI client traffic, SSH release staging (`linux-x86_64.tar.gz`), and household/office internet usage share the same home uplink.
- **Test-only five-minute (and sub-minute) peaks are UNKNOWN:** A 20-minute mean smooths out simultaneous test-phase bursts across concurrent CI jobs and worker verifications, where 1-to-5-minute egress demand commonly reaches `1.5x–2.5x` the 20-minute average unless paced by worker slot limits or egress shaping.

### 13-hour 02-minute window totals and sustained averages (Dec 22 00:01–13:03 CET)

| Simulated test-only offload | Offloaded tests (of 23,804) | Cold home upload (decimal GB / binary GiB) |     Cold 13h02m average rate | Cold mean per test | Optimistic replay upload (decimal GB / binary GiB) | Replay reduction |   Replay 13h02m average rate | Replay mean per test |
| :-------------------------- | --------------------------: | -----------------------------------------: | ---------------------------: | -----------------: | -------------------------------------------------: | ---------------: | ---------------------------: | -------------------: |
| **20% tests**               |                      ~4,761 |                    `224 GB` (`208.62 GiB`) | **38.19 Mbps** (`4.77 MB/s`) |         `47.05 MB` |                            `145 GB` (`135.04 GiB`) |         `-35.3%` | **24.72 Mbps** (`3.09 MB/s`) |           `30.46 MB` |
| **30% tests**               |                      ~7,141 |                    `307 GB` (`285.92 GiB`) | **52.34 Mbps** (`6.54 MB/s`) |         `42.99 MB` |                            `188 GB` (`175.09 GiB`) |         `-38.8%` | **32.05 Mbps** (`4.01 MB/s`) |           `26.33 MB` |
| **50% tests**               |                     ~11,902 |                    `455 GB` (`423.75 GiB`) | **77.58 Mbps** (`9.70 MB/s`) |         `38.23 MB` |                            `248 GB` (`230.97 GiB`) |         `-45.5%` | **42.28 Mbps** (`5.29 MB/s`) |           `20.84 MB` |

_Daily data-cap implication:_ Even a single 13-hour daytime window transfers `145–455 GB` from the home ISP uplink (extrapolating to roughly `4.3–13.7 TB/month` across 30 active days before compression), so any ISP monthly upload/total data cap is a first-order check alongside link Mbps.

### Busy 20-minute burst at 50% test offload (`1,200 s`) and required raw home upload

During the simulated busy 20-minute burst at 50% test offload, two workers required **`21.68 GiB` (`23.28 decimal GB`) cold** or **`12.37 GiB` (`13.28 decimal GB`) warm**. Because saturating a home uplink at 100% causes router bufferbloat—spiking RTT by hundreds of milliseconds, starving TCP ACKs on inbound downloads, degrading developer `dev-remote` sessions, and risking `worker_timeout_s: 30` keepalive evictions—Azure RBE traffic must be budgeted to a fraction (recommended **$\le 70\%$**, conservative **$\le 50\%$**) of verified sustained home upload:

| 20-minute burst regime (50% test offload) | Payload volume (`1,200 s`) |  20-min sustained payload rate | Required raw home uplink @ 80% RBE cap | Required raw home uplink @ 70% RBE cap (Recommended) | Required raw home uplink @ 50% RBE cap (Conservative) | Sensitivity: +15% protocol/WireGuard overhead @ 70% cap | Sensitivity: hypothetical 2:1 zstd wire ratio (+15% overhead) @ 70% cap |
| :---------------------------------------- | :------------------------- | -----------------------------: | -------------------------------------: | ---------------------------------------------------: | ----------------------------------------------------: | ------------------------------------------------------: | ----------------------------------------------------------------------: |
| **Warm cache**                            | `12.37 GiB` (`13.28 GB`)   |  **88.55 Mbps** (`11.07 MB/s`) |                           `110.7 Mbps` |                                       **126.5 Mbps** |                                          `177.1 Mbps` |                                          **145.5 Mbps** |                                 `~72.7 Mbps` _(unverified compression)_ |
| **Cold cache**                            | `21.68 GiB` (`23.28 GB`)   | **155.19 Mbps** (`19.40 MB/s`) |                           `194.0 Mbps` |                                       **221.7 Mbps** |                                          `310.4 Mbps` |                                          **255.0 Mbps** |                                `~127.5 Mbps` _(unverified compression)_ |

### Candidate home WAN upload tier matrix (uncompressed payload basis)

To map both the 2026-12-23 hub-site speeds (`260 Mbps` at 1 connection, `~340 Mbps` degraded at 8 connections, `~520 Mbps` at 4 connections) and potentially lower end-to-end rates over the unmeasured Tailscale-to-Azure path, the table below compares sustained uplink tiers against transfer time for the 50% 20-minute burst, single-blob fetch time against the `600 s` worker `max_download_timeout_s`, and maximum safe offload posture:

|      If measured sustained home upload is... | Time to send 50% 20-min **warm** burst (`12.37 GiB`) at 100% link | Time to send 50% 20-min **cold** burst (`21.68 GiB`) at 100% link | `500 MiB` input fetch time @ 70% share (`600 s` timeout) | Readiness / maximum safe offload tier (before verifying zstd wire ratio)                                                                                                                                                                  |
| -------------------------------------------: | ----------------------------------------------------------------: | ----------------------------------------------------------------: | -------------------------------------------------------: | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
|              **25 Mbps** (typical cable low) |                                      `70.8 min` (`3.54x` overrun) |                                     `124.2 min` (`6.21x` overrun) |                                                `239.7 s` | **Not viable** for 20–50% offload (even 20% 13h warm average `24.7 Mbps` saturates link 100%).                                                                                                                                            |
|               **50 Mbps** (mid cable / VDSL) |                                      `35.4 min` (`1.77x` overrun) |                                      `62.1 min` (`3.10x` overrun) |                                                `119.8 s` | **1-worker low-slot canary only** ($\le 10\text{--}15\%$ warm offload, and only if zstd achieves $\ge 2:1$ wire reduction with SQM shaping).                                                                                              |
|      **100 Mbps** (high cable / entry fiber) |                                    `17.7 min` (`88.5%` of window) |                                      `31.0 min` (`1.55x` overrun) |                                                 `59.9 s` | **Marginal for 50% burst:** viable for **1 worker / 20–30% warm offload**; two cold workers at 50% will queue and saturate uplink for 31+ min.                                                                                            |
|                                 **150 Mbps** |                                    `11.8 min` (`59.0%` of window) |                                      `20.7 min` (`1.03x` overrun) |                                                 `39.9 s` | Viable for **20–30% offload** and **50% warm** (`88.6 Mbps` = `59%` share); cold 2-worker start at 50% still saturates link (`103.5%`). Warm one worker at a time.                                                                        |
|       **250–300 Mbps** (mid symmetric fiber) |                                `7.1–5.9 min` (`35–30%` of window) |                              `12.4–10.3 min` (`62–52%` of window) |                                            `24.0–20.0 s` | **Viable for 1 then 2 workers up to 50% warm and cold** (20-min cold burst with +15% overhead uses `71–85%` of link; keep 5-min burst monitoring active).                                                                                 |
| **500–1,000 Mbps** (gigabit symmetric fiber) |                                 `3.5–1.8 min` (`18–9%` of window) |                                `6.2–3.1 min` (`31–16%` of window) |                                             `12.0–6.0 s` | **Comfortably viable across all simulated tiers (`20/30/50%` cold & warm)** with ample headroom for 5-minute spikes and developer `dev-remote` traffic; bottleneck shifts to `headcrash` `/mnt/cache` NVMe I/O and per-stream RTT window. |

### Why scaling 1 worker -> 2 workers is non-linear for cold and miss bursts

Two independent 450 GiB worker caches each suffer their own cold misses on shared toolchains, test runtimes, and newly linked Rust test binaries:

- **1 Azure `Standard_D16ads_v5` worker first:** Halves concurrent remote slots (e.g. starting at `8–12` slots, scaling to `16`) and eliminates duplicate cross-worker fetches of shared dependencies while measuring the real compressed wire byte-to-logical-byte ratio and real 1-minute / 5-minute peak rates on `headcrash`.
- **2 Azure `Standard_D16ads_v5` workers second:** Never cold-start both workers simultaneously on live traffic unless verified sustained Tailscale-path upload to Azure exceeds **255 Mbps** without multi-stream timeouts (and ideally **350+ Mbps** to absorb 5-minute peaks; note that while 4-connection hub-site upload reached `~520 Mbps`, 8-connection upload dropped to `~340 Mbps` with `3` of `45` uploads timing out). Warm worker 1 first before enabling worker 2.

---

## 4. Blocking Prerequisites

Do not register an Azure worker with `headcrash` until every item below is resolved:

1. **[UNVERIFIED — BLOCKING] `headcrash` Tailscale daemon, IPv4, and key-expiry state:** Tailscale's 2026-12-23 site network check reported working UDP, but `headcrash` host state still must be verified: confirm `tailscaled` is active on `headcrash`, authenticated on the tailnet with key expiry disabled, reachable from Azure over direct WireGuard UDP (not DERP-only), and that `rbe.dubh.org` (or the chosen MagicDNS FQDN) resolves solely to `headcrash`'s `100.64.0.0/10` Tailscale IPv4.
2. **[PARTIALLY MEASURED — BLOCKING ON TAILSCALE PATH] End-to-end Azure Tailscale upload rate, multi-stream stability, and ISP cap:** Hub-site public speed tests on 2026-12-23 under normal load measured `260 Mbps` (1 connection), `~520 Mbps` (4 connections), and `~340 Mbps` (8 connections, `3` of `45` timed out) with `~49 ms` RTT to Ashburn, but **did not measure the real Tailscale path to an Azure VM**. Repeat the sustained upload and under-load RTT/timeout measurement over Tailscale from the first Azure VM before it takes work, check 24-hour `headcrash` interface egress and whether the ISP enforces a monthly transfer cap, and shape or bound concurrency if multi-stream fan-out reproduces the 8-connection timeout behavior. If sustained end-to-end Tailscale upload headroom falls below the target tier in Section 3 (`~145 Mbps` raw uplink for 50% warm bursts at a 70% cap before compression credit, or `~255 Mbps` for simultaneous cold bursts), reduce slot count/offload share or abort two-worker expansion.
3. **[BLOCKING] Public-internet isolation of `:50051`, `:50061`, `:50071`, and `:3000` on `headcrash`:** Confirm zero home-router IPv4 port forwards / UPnP mappings / IPv6 pinholes, zero Tailscale Funnel rules, and active `headcrash` host firewall rules restricting `50051/tcp` and `50061/tcp` exclusively to `lo`, `192.168.4.0/22`, and `tailscale0` (`100.64.0.0/10`).
4. **[BLOCKING] Test-only routing deployment on `MAIN_SCHEDULER`:** Adopt and deploy [spinyfin/nativelink PR #6](https://github.com/spinyfin/nativelink/pull/6)'s `TestRunner`-only `spot_spillover` policy (`quarantine_on_connect: true`) so only Linux `TestRunner` overflow (and host-pinned `TestRunner` quarantine probes) can reach Azure Spot workers, keeping all compile/link actions off the WAN link.
5. **[BLOCKING] Linux worker HTTP/2 keepalive parity and `hub_host` / filesystem sizing:**
   - Align Linux `worker.json5` `worker_api_endpoint` with `worker-macos.json5` (`timeout: 5`, `http2_keepalive_interval_s: 10`, `http2_keepalive_timeout_s: 20`).
   - Size local storage on `Standard_D16ads_v5` so `<data>/content` (`max_bytes`), `<data>/content.exec` (`0o555` copies), `<data>/work` (`~2 GB/slot`), and `<data>/tmp` cannot overflow the ~600 GiB local NVMe (use `xfs` with `reflink=1` verified for COW block sharing on `std::fs::copy`, attach $\ge 1\text{ TiB}$ storage, or lower `max_bytes` to ~240 GiB as in [PR #5381](https://github.com/spinyfin/mono/pull/5381) with adjusted upload expectations).
   - Keep preemptible Azure Spot VMs (`evictionPolicy=Deallocate`) **out of** `release/hosts.json`, `prometheus/prometheus.yml`, `NATIVELINK_DEPLOY_KNOWN_HOSTS`, `NL_HEALTH_EXPECTED_WORKERS`, and `CI_LINUX_SANDBOX_STATUS_URLS` (matching [PR #5381](https://github.com/spinyfin/mono/pull/5381)) until `controller.py` and `hub-health.sh` explicitly partition `worker_tier=spot` workers from static hosts.
6. **[BLOCKING] Headcrash `/mnt/cache` disk stall remediation check:** [ci-worker-runbook.md](../../../remote-execution/runbooks/ci-worker-runbook.md) O12 recorded `headcrash`'s `/mnt/cache` NVMe (`nvme1`) hitting queue depth ~140 and `45–85 ms` write latency at 96% fullness on 2026-12-09. Confirm `headcrash` CAS store health (`nativelink_hub_store_health_timeouts_total == 0`, `/status` HTTP 200) is clean before adding WAN ByteStream read load.

---

## 5. Future Read-Only Verification Commands and Stop Conditions

> [!IMPORTANT]
> **No `headcrash` or Azure VM commands below were executed during this investigation** (only the 2026-12-23 hub-site public speed-test, Ashburn RTT, and Tailscale UDP check in Section 3 were recorded). Every snippet below is strictly read-only (no state mutations, no package installs, no synthetic flood traffic) for future execution by an authorized human on `headcrash` and on a candidate Azure VM.

### A. Verify `headcrash` Tailscale state and public-exposure boundaries (run on `headcrash`)

```sh
# 1. Tailscale daemon health, tailnet IPv4, and key expiry (must be active + expiry disabled)
systemctl is-active tailscaled
tailscale ip -4
tailscale status --json | python3 -c '
import json, sys
s = json.load(sys.stdin)
self_node = s.get("Self", {})
print("BackendState:", s.get("BackendState"))
print("DNSName:", self_node.get("DNSName"))
print("TailscaleIPs:", self_node.get("TailscaleIPs"))
print("KeyExpiry:", self_node.get("KeyExpiry") or "disabled")
print("Relay (home DERP):", self_node.get("Relay"))
'

# 2. Confirm Tailscale Funnel / Serve are NOT exposing any port publicly
tailscale funnel status 2>&1 || true
tailscale serve status 2>&1 || true

# 3. Verify NativeLink listen sockets (:50051, :50061, and loopback-only :50071) and host firewall
ss -ltnp '( sport = :50051 or sport = :50061 or sport = :50071 or sport = :3000 or sport = :9090 or sport = :9108 )'
ip -br addr
sudo ufw status numbered

# 4. Read-only hub health and current Prometheus egress baseline (5m and 20m transmit rates in Mbps)
set -a && . ~/nativelink-macos-hub/hub.env && set +a
~/nativelink-macos-hub/hub-health.sh --journal-unit nativelink-macos-hub.service
curl -fsSG 'http://127.0.0.1:9090/api/v1/query' \
  --data-urlencode 'query=rate(node_network_transmit_bytes_total{instance="headcrash",device!~"lo|docker.*|veth.*"}[5m]) * 8 / 1e6'
curl -fsSG 'http://127.0.0.1:9090/api/v1/query' \
  --data-urlencode 'query=max_over_time((rate(node_network_transmit_bytes_total{instance="headcrash",device!~"lo|docker.*|veth.*"}[5m]) * 8 / 1e6)[24h:1m])'
```

### B. Verify direct WireGuard vs. DERP relay, RTT, and DNS (run on authorized Azure candidate VM)

```sh
# 1. Confirm peer path to headcrash is DIRECT UDP (CurAddr non-empty) and NOT stuck on DERP relay,
#    and record WireGuard RTT (expect ~49 ms to Ashburn; stop if DERP-relayed or RTT > 60 ms).
tailscale status --json | python3 -c '
import json, sys
s = json.load(sys.stdin)
for _, peer in (s.get("Peer") or {}).items():
    host = (peer.get("HostName") or "").lower()
    dns = (peer.get("DNSName") or "").lower()
    if "headcrash" in host or "headcrash" in dns:
        print("HostName:", peer.get("HostName"))
        print("TailscaleIPs:", peer.get("TailscaleIPs"))
        print("CurAddr (must be non-empty ip:port for direct UDP):", peer.get("CurAddr"))
        print("Relay (informational fallback region):", peer.get("Relay"))
        print("Active:", peer.get("Active"), "Online:", peer.get("Online"))
        print("RxBytes:", peer.get("RxBytes"), "TxBytes:", peer.get("TxBytes"))
'
tailscale ping --c 10 --until-direct=true headcrash

# 2. Verify hub_host DNS resolves ONLY to a 100.64.0.0/10 Tailscale IPv4 (never a public IP)
#    and demonstrate why bare rbe.local fails without /etc/hosts under nsswitch mdns4_minimal.
grep '^hosts:' /etc/nsswitch.conf
getent ahostsv4 rbe.dubh.org
python3 -c '
import ipaddress, socket
addrs = {info[4][0] for info in socket.getaddrinfo("rbe.dubh.org", 50051, socket.AF_INET, socket.SOCK_STREAM)}
net = ipaddress.IPv4Network("100.64.0.0/10")
print("Resolved IPv4s:", sorted(addrs))
assert addrs and all(ipaddress.IPv4Address(a) in net for a in addrs), f"Refusing non-Tailscale resolution: {addrs}"
'

# 3. Read-only HTTP /status check against hub :50051 and verify :50071 admin is NOT reachable
curl -sS --connect-timeout 5 --max-time 10 -o /dev/null \
  -w 'hub_50051_status=%{http_code} tcp_connect=%{time_connect}s total=%{time_total}s\n' \
  http://rbe.dubh.org:50051/status
curl -sS --connect-timeout 3 --max-time 5 -o /dev/null \
  -w 'hub_50071_admin_must_fail=%{http_code}\n' \
  http://rbe.dubh.org:50071/status || echo "EXPECTED: :50071 unreachable over tailnet"
```

### C. Verify Azure VM host isolation, sandbox readiness, and local cache filesystem (read-only on Azure VM)

```sh
# 1. Architecture, Ubuntu 26.04 baseline, unprivileged userns sysctls, and unprivileged bwrap probe
uname -m
. /etc/os-release && echo "$PRETTY_NAME ($VERSION_CODENAME)"
sysctl kernel.apparmor_restrict_unprivileged_userns user.max_user_namespaces
unshare -Urm true && echo "UNPRIVILEGED_USERNS_OK"

# 2. Confirm zero public listeners on eth0 and zero cloud Managed Identity / IMDS token exposure
ip -br -4 addr
ss -ltnup
curl -sS --connect-timeout 2 --max-time 3 -H Metadata:true \
  'http://169.254.169.254/metadata/identity/oauth2/token?api-version=2018-02-01&resource=https://management.azure.com/' \
  || echo "EXPECTED: no managed identity or IMDS blocked"

# 3. Inspect local NVMe capacity and filesystem type/reflink capability before choosing store_cap
lsblk -o NAME,SIZE,TYPE,FSTYPE,MOUNTPOINT,MODEL
df -Th
```

### D. Live upload-budget monitoring queries during canary rollout (read-only on `headcrash`)

```sh
# 1. 1-minute, 5-minute, and 20-minute home upload rates on headcrash (tailscale0 and physical NIC) in Mbps
for win in 1m 5m 20m; do
  echo "=== Window: $win ==="
  curl -fsSG 'http://127.0.0.1:9090/api/v1/query' \
    --data-urlencode "query=rate(node_network_transmit_bytes_total{instance=\"headcrash\",device=~\"tailscale0|en.*|eth.*\"}[$win]) * 8 / 1e6"
done

# 2. Compare logical CAS served bytes/s (uncompressed) vs tailscale0 physical transmit bytes/s
#    to measure effective live zstd wire compression + framing ratio during canary tests
curl -fsSG 'http://127.0.0.1:9090/api/v1/query' \
  --data-urlencode 'query=sum(rate(nativelink_cache_lookup_read_bytes_total{cache_type=~"cas_small|cas_large"}[5m])) * 8 / 1e6'

# 3. Watch for silence/kill evictions, scheduler timeouts, or store stat timeouts in the last 15m
journalctl --unit nativelink-macos-hub.service --since -15min --output cat | \
  grep -cE 'Worker timed out|did not acknowledge a kill|Timing out operation|stat timed out' || true
```

### Hard stop conditions (abort or immediately pause cloud worker traffic)

Stop the canary or disable `nativelink-worker.service` on the Azure host(s) immediately if **any** of the following holds:

1. **Public exposure detected:** Port `50051`, `50061`, `50071`, `3000`, `9090`, or `9108` on `headcrash` (or SSH `22` / `9100` / `9787` on an Azure worker) accepts connections from outside the office LAN and `tailscale0`.
2. **DERP relay fallback or excessive RTT:** `tailscale status --json` shows `CurAddr` empty (traffic relayed via Tailscale DERP TCP servers) for $> 60\text{ s}$, or direct WireGuard RTT exceeds `60 ms` (capping single-stream worker->hub ByteStream uploads below `8.7 Mbps`), or under-load RTT increases by $> +25\text{ ms}$ over idle RTT (home uplink bufferbloat).
3. **Home upload budget breach:** 5-minute `headcrash` WAN interface transmit rate exceeds **70% of measured sustained home upload** (or `tailscale0` 5-minute egress exceeds **60% of measured sustained home upload**), or developer `dev-remote` / office CI steps experience `DEADLINE_EXCEEDED` (`60 s` cache timeout) or status-watchdog bad ticks (`503` / `timeout`).
4. **Worker keepalive evictions or download/upload timeouts:** Any `Worker timed out, removing from pool`, `Worker did not acknowledge a kill in time`, or `DEADLINE_EXCEEDED` on `max_download_timeout_s` / `max_upload_timeout_s` attributed to the Azure worker in `nativelink-macos-hub.service` logs.
5. **Hub `/mnt/cache` saturation:** `nativelink_hub_store_health_timeouts_total` increments (`FilesystemStore::check_health: stat timed out`) or `/status` returns `503` under concurrent cold-cache reads.
6. **Worker disk headroom breach:** Free space on the Azure worker's store filesystem drops below `15%` or `40 GB` (indicating `<content_path>.exec` + `work/` + `tmp/` growth beyond `eviction_policy.max_bytes`).

---

## 6. Staged Readiness Checklist (Unvalidated — For Future Rollout)

None of the items below have been executed or validated live. Complete Gate A in full before provisioning Gate B, and soak Gate B for at least one full daytime workload cycle before considering Gate C.

### Gate A — Pre-cloud prerequisites (`headcrash`, home WAN, and repository support)

- [ ] Verify `tailscaled` is active on `headcrash` with key expiry disabled, and record its `100.64.0.0/10` IPv4.
- [ ] Verify `rbe.dubh.org` (or chosen MagicDNS FQDN) resolves exclusively to `headcrash`'s Tailscale IPv4.
- [ ] Audit home router NAT/UPnP/IPv6 firewall, Tailscale Funnel, and `headcrash` `ufw` so `:50051` and `:50061` are reachable only from `lo`, `192.168.4.0/22`, and `tailscale0`, and `:50071` stays strictly `127.0.0.1`.
- [ ] Confirm ISP monthly cap policy and 24-hour daytime baseline upload on `headcrash` alongside the 2026-12-23 hub-site public speed-test baseline (`260 Mbps` 1x, `~520 Mbps` 4x, `~340 Mbps` 8x with `3/45` timeouts); set a provisional 70% RBE upload budget ceiling pending Gate B's real-Tailscale-path repeat (and enable router SQM `cake` / `fq_codel` if multi-stream upload load causes timeouts or inflates RTT by $> 25\text{ ms}$).
- [ ] Confirm `headcrash` `/mnt/cache` NVMe stall investigation (`O12`) is healthy (`0` store health timeouts).
- [ ] Land and deploy repository prerequisites: [spinyfin/nativelink PR #6](https://github.com/spinyfin/nativelink/pull/6) `TestRunner`-only `spot_spillover` routing (`quarantine_on_connect: true`), Linux `worker.json5` HTTP/2 keepalive settings (`10 s` / `20 s`), and Spot-worker exclusion/partitioning from `hosts.json` and `NL_HEALTH_EXPECTED_WORKERS`.

### Gate B — Phase 1: Single Azure Spot `Standard_D16ads_v5` worker canary

- [ ] Provision one **Spot** x86_64 Ubuntu 26.04 LTS `Standard_D16ads_v5` VM (Spot eviction policy `Deallocate`, never `Delete`, with a single-word lowercase `^[a-z]+$` hostname such as `azurespotalpha`, matching the onboarding runbook in [PR #5381](https://github.com/spinyfin/mono/pull/5381)) in the lowest-RTT Azure region to the home hub (e.g. Ashburn at `~49 ms` site RTT), with **zero** inbound public NSG rules and **no** Azure Managed Identity.
- [ ] Configure `ufw` (`tailscale0`-only inbound; block non-root `169.254.169.254`), disable `PasswordAuthentication`, scope `PermitListen 127.0.0.1:19781 127.0.0.1:19782`, set `kernel.apparmor_restrict_unprivileged_userns = 0`, and match `_RUNTIME_TOOLS` paths against on-prem Linux peers.
- [ ] Format local ephemeral NVMe cache volume (`xfs -m reflink=1` verified for COW `content.exec` sharing, or `ext4` with `max_bytes` capped at `240 GiB` as in [PR #5381](https://github.com/spinyfin/mono/pull/5381) so `content + content.exec + work + tmp` stay under `85%` of volume capacity).
- [ ] Join tailnet using a `tag:azure-rbe-worker` pre-authorized key (key expiry disabled) with Tailscale ACLs permitting only `tag:azure-rbe-worker -> headcrash:50051,50061` and required inbound deploy/scrape ports (`22`, `9100`, and `9787` if drift gate is active).
- [ ] Verify direct UDP WireGuard path (`CurAddr` populated, not DERP) and direct RTT consistent with the `~49 ms` Ashburn baseline (`< 60 ms` hard stop), verify `http://rbe.dubh.org:50051/status` HTTP `200` and `:50071` unreachable, **and repeat the 1/4/8-stream upload and under-load RTT check over the real Tailscale path between `headcrash` and the VM before enabling the worker to take work** (locking in the 70% RBE upload budget from the real path and confirming zero upload timeouts).
- [ ] Install and smoke-test `action-sandbox.sh`, `nativelink-sandbox-sync.timer`, `nativelink-sandbox-status.service` (bound to Tailscale IPv4), and `prometheus-node-exporter` (`setup-ubuntu.sh --mode worker`) **before** starting `nativelink-worker.service`.
- [ ] Start `nativelink-worker.service` with the host quarantined under `spot_spillover` (`quarantine_on_connect: true`) and conservative slots (or `16` slots per [PR #5381](https://github.com/spinyfin/mono/pull/5381) once uplink/RAM headroom is confirmed), then run a **test-only sandbox probe** rather than `--remote_default_exec_properties=worker-host=<spot-host>`: under [spinyfin/nativelink PR #6](https://github.com/spinyfin/nativelink/pull/6), only `TestRunner` actions receive `spot_eligible=1`, so pinning `worker-host` on every action re-keys `Rustc`/non-test actions onto a Spot host that can never schedule them. Instead, scope `worker-host=<spot-host>` strictly to `TestRunner` spawns (for example via an unregistered probe execution platform declaring `exec_properties = {"OSFamily": "linux", "test.worker-host": "<spot-host>"}` passed with `--extra_execution_platforms` and `--nocache_test_results` on `//tools/test-sandbox/...`, keeping compile actions unpinned at `OSFamily=linux` so they hit `SHARED_AC` or run on local Linux workers), verify every sandbox check passes on the quarantined Spot host, and then release `<spot-host>` from quarantine (`POST /admin/scheduler/MAIN_SCHEDULER/set_spot_quarantine/<spot-host>/0`) so Linux `TestRunner` overflow spills onto it when local Linux capacity is full.
- [ ] Measure 1-minute, 5-minute, and 20-minute `tailscale0` and WAN egress Mbps, physical-to-logical compression ratio, RTT under load, and worker evictions across a full daytime peak before advancing.

### Gate C — Phase 2: Second Azure Spot `Standard_D16ads_v5` worker expansion

- [ ] Confirm Gate B 5-minute peak home upload on `headcrash` stayed well within the 70% uplink budget with headroom for a second worker's cold warm-up (and warm worker 1's cache before bringing worker 2 online, never cold-starting both together on constrained uplinks).
- [ ] Repeat Gate B host hardening, direct-UDP WireGuard and Tailscale-path verification, and the quarantined `TestRunner`-only `//tools/test-sandbox/...` probe on the second Spot `Standard_D16ads_v5` host (e.g. `azurespotbravo` per [PR #5381](https://github.com/spinyfin/mono/pull/5381)).
- [ ] Keep both Spot VMs out of `release/hosts.json`, `prometheus/prometheus.yml`, `NATIVELINK_DEPLOY_KNOWN_HOSTS`, `NL_HEALTH_EXPECTED_WORKERS`, and `CI_LINUX_SANDBOX_STATUS_URLS` until static-fleet rollout and health checks partition `worker_tier=spot` workers from static hosts.
- [ ] Monitor combined test-only spillover across daytime busy windows (comparing observed offload share against the `20% / 30% / 50%` upload tiers) while enforcing the Section 5 hard stop conditions.

### Out-of-scope follow-up repository changes (not modified in this report)

1. **Deploy `TestRunner`-only Spot spillover routing:** Adopt [spinyfin/nativelink PR #6](https://github.com/spinyfin/nativelink/pull/6) in `spinyfin/mono` (`spot_spillover` on `MAIN_SCHEDULER`, `local_only` / `worker_tier` / `worker-host` exact properties, and probe-only `test.worker-host` execution platforms) so Azure Spot Linux workers accept only `TestRunner` spillover and quarantined `TestRunner` probes.
2. **Linux `worker.json5` HTTP/2 keepalive parity:** Add `timeout: 5`, `http2_keepalive_interval_s: 10`, and `http2_keepalive_timeout_s: 20` to `tools/remote-execution/nativelink/headcrash-worker/worker.json5` (and pin in `tests/config_test.sh`) so WAN Linux workers detect dead connections within `hub.json5`'s `worker_timeout_s: 30`.
3. **Ephemeral cloud worker tolerance in `release/controller.py` and `hub-health.sh`:** Decouple optional/cloud workers from `fleet_ready`'s hard requirement that every `hosts.json` entry be online simultaneously before any Mac or on-prem Linux worker release can deploy.
