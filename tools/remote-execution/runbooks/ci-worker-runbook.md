---
title: CI worker host runbook (macOS and Linux)
reconciled: "2026-12-29"
# A step's `hosts=` value matches a host name, a class name, or an os
# (`mac` or `linux`); several may be given comma-separated. No `hosts=`
# means every host.
classes:
  mac-studio: { os: mac, notes: "Mac17,14, 18 cores, 64 GB, 994 GB internal disk" }
  m6-mini: { os: mac, notes: "Mac18,5, 12 cores, 16 GB, 228 GB internal disk" }
  m4-mini: { os: mac, notes: "Mac16,10, 10 cores, 16 GB, 228 or 460 GB internal disk" }
  beelink-ser:
    { os: linux, notes: "AMD Beelink SER mini PC; ships reserving 32 GB of RAM for the iGPU" }
  nuc11: { os: linux, notes: "Intel NUC11PAHi5 (board NUC11PABi5)" }
  azure-spot:
    {
      os: linux,
      notes: "Azure Spot Standard_F32ads_v7 (32 vCPUs, 128 GiB RAM, four 880 GiB disposable local NVMe disks, one used); remote-execution worker only",
    }
hosts:
  gravitas: { class: mac-studio, os: mac, notes: "28 slots, 4 macos-arm64 + 2 bazel-any agents" }
  killingtime: { class: mac-studio, os: mac, notes: "28 slots, 4 macos-arm64 + 2 bazel-any agents" }
  determinist:
    {
      class: m6-mini,
      os: mac,
      notes: "12 slots; CI output bases, worker data and repobin cache on /Volumes/build-storage",
    }
  rascal:
    {
      class: m6-mini,
      os: mac,
      notes: "10 slots; CI output bases, worker data and repobin cache on /Volumes/build-storage",
    }
  arbitrary:
    {
      class: m6-mini,
      os: mac,
      notes: "10 slots; CI output bases, worker data and repobin cache on /Volumes/build-storage",
    }
  anaplian:
    {
      class: m4-mini,
      os: mac,
      notes: "12 slots; external 4 TB /Volumes/ssd; also runs the appoint browser host",
    }
  skaffen:
    {
      class: m4-mini,
      os: mac,
      notes: "12 slots; external 4 TB /Volumes/ssd; also runs the appoint browser host",
    }
  zakalwe:
    {
      class: m4-mini,
      os: mac,
      notes: "12 slots, 25 GB store; external 2 TB /Volumes/ssd; runs the Beszel hub",
    }
  headcrash:
    {
      class: beelink-ser,
      os: linux,
      notes: "NativeLink hub, Prometheus/Grafana, Linux worker (16 slots), 2 agents",
    }
  empiricist: { class: beelink-ser, os: linux, notes: "Linux worker (20 slots), 2 agents" }
  zoologist: { class: nuc11, os: linux, notes: "Linux worker (3 slots), 1 agent; BIOS 0058" }
  diziet: { class: nuc11, os: linux, notes: "Linux worker (3 slots), 1 agent; BIOS 0051" }
  ethicsgradient:
    {
      class: beelink-ser,
      os: linux,
      status: onboarding,
      notes: "4 TB; being set up as a Linux worker + Buildkite agents (no hub role)",
    }
  horza:
    {
      class: azure-spot,
      os: linux,
      status: planned,
      notes: "First F32ads v7 Spot Linux worker (32 slots, one 880 GiB disposable NVMe disk, 240 GiB initial ext4 CAS cap / provisional 450 GiB target; test-only routing gate, no Buildkite agent)",
    }
  balveda:
    {
      class: azure-spot,
      os: linux,
      status: planned,
      notes: "Second F32ads v7 Spot Linux worker (32 slots; needs the Spot vCPU quota raised to 64; onboard only after horza passes test-only routing, drain, and eviction/rejoin gates)",
    }
---

# CI worker host runbook (macOS and Linux)

How to bring a new machine into the CI build farm, as a Buildkite agent host, a NativeLink remote-execution worker for the hub on `headcrash`, and a monitored node on the tailnet. It covers Apple silicon Macs (Mac minis and Mac Studios), local x86-64 Linux mini PCs on Ubuntu Server (`beelink-ser`, `nuc11`), and an Azure Spot Linux worker path (`azure-spot`: creating one then two `Standard_D16ads_v5` VMs that run a NativeLink remote-execution worker only, with persistent OS-disk configuration, fail-closed ephemeral local SSD initialization, private hub connectivity, and a verified test-only routing gate before admitting any work, plus pausing and deleting the VMs). Each section has a macOS part and a Linux part where they differ; per-host values are in tables rather than repeated sections.

Fleet state recorded here was last reconciled on 2026-12-09 against the hosts and against `main`. Where this runbook and a file in the repository disagree, the repository is the reference:

- [`tools/remote-execution/README.md`](../README.md): the hub, routing, versions, fork changes, volume probe, fseventsd monitoring.
- [`tools/remote-execution/nativelink/release/README.md`](../nativelink/release/README.md) and [`release/hosts.json`](../nativelink/release/hosts.json): how worker binaries and configs are built, signed and rolled out. `hosts.json` is the inventory of record for slots, store caps and data paths.
- [`tools/remote-execution/nativelink/macos-worker-signing.md`](../nativelink/macos-worker-signing.md): the signed Mac worker and its macOS privacy grants.
- [`tools/remote-execution/disk-budget.md`](../disk-budget.md): Mac disk headroom and the external output-base disk.
- [`tools/remote-execution/prometheus/README.md`](../prometheus/README.md) and [`grafana/README.md`](../grafana/README.md): monitoring, published by Buildkite.
- [`.buildkite/linux-agents-runbook.md`](../../../.buildkite/linux-agents-runbook.md): the Linux agents and Linux workers, power-loss recovery, the action sandbox.

## Interactive use

To work through a host onboarding together, run the local checklist server and open it in a browser. It shows only the steps that apply to the host you pick, and lets you tick them off as you go; an agent working over SSH ticks steps from its side and they appear in the page within a couple of seconds.

```sh
bazel run //tools/remote-execution/runbooks:serve
# then open http://127.0.0.1:8765/  (options: --port N, --runbook PATH, --state-dir DIR)
```

The server uses only the Python standard library and listens on 127.0.0.1 only. This file is re-read on every page load, so edits to the runbook show up without a restart. Tick state is not stored in git: it is kept per host in `~/.local/state/ci-runbook/<host>.json` (`$XDG_STATE_HOME/ci-runbook` if that is set), keyed by step id, with who ticked each step and when. Ids that no longer exist in the runbook are ignored, not deleted.

An agent reads and updates the same state over HTTP. The optional JSON body names who is ticking (default `human`); an unknown host or step id, or a step that does not apply to the host, gets a 404 with a message saying so.

```sh
curl -s http://127.0.0.1:8765/api/state/<host>
curl -s -X POST http://127.0.0.1:8765/api/tick/<host>/a7 -d '{"by": "agent"}'
curl -s -X POST http://127.0.0.1:8765/api/untick/<host>/a7
```

## Step format

The front matter above defines the host classes and the host list. Every step is a task-list item whose line ends in an attribute block, so a tool can render the runbook per host and keep tick state outside git:

```markdown
- [ ] Install the worker config and plist with this host's values {#j3 who=claude hosts=mac}
```

- `#id`: unique, short, prefixed with the section letter. An id is never reused for a different step; a removed step's id is retired. Prose refers to steps by id in upper case (J3).
- `who`: who does it.
  - `at-mac`: keyboard and display on the machine itself (Setup Assistant, BIOS/UEFI setup), Mac or Linux.
  - `laptop`: you, from your laptop, usually because it needs a password or your GitHub/Buildkite credentials.
  - `browser`: you, in a web console (Tailscale admin, Beszel, DNS).
  - `screen-sharing`: you, on the Mac's own screen, locally or over Screen Sharing (`open vnc://<host>.local`): privacy grants, auto-login, Keychain.
  - `claude`: can be run over SSH by an agent once the setup sudo rule from B4 is in place.
- `hosts`: a host name, a class, or an os from the front matter, comma-separated; omitted means every host.

The step's details follow as indented paragraphs and code blocks. `<host>` in a command is the machine's short name. Replace other `<...>` placeholders before running a block. Unless labelled Laptop, commands run in the named host's login shell; Linux shell blocks use Bash. Follow document order, not numeric id order: moved steps retain their ids and tick state. The [dependency audit](ci-worker-order-audit.md) lists every step for each host class. Commands configure a new, idle host; maintenance must follow the stated stop/drain preconditions. GUI and BIOS actions remain manual.

## Fleet at a glance

### macOS hosts

| Host          | Model                 | Cores / RAM | Internal disk | `/Volumes/ssd`                                  | External build disk                                                   | Worker slots | Store cap | `NL_WORKER_DATA`                                   | Buildkite agents (`macos-arm64` + `bazel-any`) |
| ------------- | --------------------- | ----------- | ------------- | ----------------------------------------------- | --------------------------------------------------------------------- | ------------ | --------- | -------------------------------------------------- | ---------------------------------------------- |
| `gravitas`    | Mac17,14 (Mac Studio) | 18 / 64 GB  | 994 GB        | 250 GB quota volume, internal (F1 starts 100 G) | none                                                                  | 28           | 40 GB     | `~/nativelink/v1.8`                                | 4 + 2                                          |
| `killingtime` | Mac17,14 (Mac Studio) | 18 / 64 GB  | 994 GB        | 250 GB quota volume, internal (F1 starts 100 G) | none                                                                  | 28           | 40 GB     | `~/nativelink/v1.8`                                | 4 + 2                                          |
| `determinist` | Mac18,5 (M6 mini)     | 12 / 16 GB  | 228 GB        | 40 GB quota volume, internal                    | 2 TB `/Volumes/build-storage` (CI output bases, worker data, repobin) | 12           | 40 GB     | `/Volumes/build-storage/nativelink/v1.8`           | 2 + 2                                          |
| `rascal`      | Mac18,5 (M6 mini)     | 12 / 16 GB  | 228 GB        | 40 GB quota volume, internal                    | 2 TB `/Volumes/build-storage` (CI output bases, worker data, repobin) | 10           | 40 GB     | `/Volumes/build-storage/nativelink/v1.8`           | 2 + 2                                          |
| `arbitrary`   | Mac18,5 (M6 mini)     | 12 / 16 GB  | 228 GB        | 40 GB quota volume, internal                    | 2 TB `/Volumes/build-storage` (CI output bases, worker data, repobin) | 10           | 40 GB     | `/Volumes/build-storage/nativelink/v1.8`           | 2 + 2                                          |
| `anaplian`    | Mac16,10 (M4 mini)    | 10 / 16 GB  | 460 GB        | external 4 TB USB SSD                           | (the SSD)                                                             | 12           | 40 GB     | `~/nativelink/v1.8`                                | 2 + 2                                          |
| `skaffen`     | Mac16,10 (M4 mini)    | 10 / 16 GB  | 460 GB        | external 4 TB USB SSD                           | (the SSD)                                                             | 12           | 40 GB     | `~/nativelink/v1.8`                                | 2 + 2                                          |
| `zakalwe`     | Mac16,10 (M4 mini)    | 10 / 16 GB  | 228 GB        | external 2 TB PCIe SSD                          | `/Volumes/ssd/bazel/ci-output-bases`                                  | 12           | 25 GB     | `~/nativelink-data/v1.8` (to move back to the SSD) | 2 + 2                                          |

Common to every Mac:

| Item              | Value                                                                                                                                                                                                                                                                                                    |
| ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| macOS             | 27.2.1 (26B131). FileVault off, automatic login as `brianduff`. A Mac that ships with something newer stays on it.                                                                                                                                                                                       |
| Account           | Short name `brianduff`. Worker plist, action wrapper and every launchd job use `/Users/brianduff`.                                                                                                                                                                                                       |
| Xcode             | `/Applications/Xcode-27.2.0.app` (27B52, selected; `Xcode.app` symlinks to it; pinned by `.bazelrc` `build:macos --xcode_version=27.2.0.27B52`) and `/Applications/Xcode-26.5.0.app` (17F42).                                                                                                            |
| Buildkite         | Org `flunge`, Default cluster, one agent token per host. Agent 3.138.x from Homebrew. Two LaunchAgents: `homebrew.mxcl.buildkite-agent@3` (`queue=macos-arm64`) and `homebrew.mxcl.buildkite-agent@3-bazel-any` (`queue=bazel-any`), all tagged `os=darwin,arch=arm64`.                                  |
| NativeLink worker | `~/nativelink/nativelink`, Developer ID signed (`com.brianduff.nativelink`, team `6ZYE3S7J62`), reporting `nativelink 1.8.6+spinyfin.c19612069f4c`. Deployed by the gated release pipeline from `release/hosts.json`. Registers with the hub as `rbe.local` on ports 50051 and 50061 over the wired LAN. |
| CI paths          | `/Volumes/ssd/bazel/disk_cache`, `/Volumes/ssd/bazel/repo_cache` (`.ci.bazelrc`), output bases under `/private/var/tmp/bazel_darwin_ci_output_base` (`.ci.darwin.startup.bazelrc`), which must be case-insensitive APFS.                                                                                 |
| Network           | Wired Ethernet on the hub's LAN (192.168.4.0/22), Wi-Fi off, Homebrew `tailscaled` as a root daemon. CI reaches the hub as `rbe.dubh.org` (its Tailscale address); workers as `rbe.local` (mDNS on the LAN).                                                                                             |
| Monitoring        | Beszel agent on the Tailscale address, port 45876 (hub at `https://zakalwe.taildbc1e.ts.net`). node_exporter 9100, volume probe 9111, fseventsd monitor 9112, all on the Tailscale address, scraped by Prometheus on `headcrash`.                                                                        |
| Signing           | `Apple Distribution: Brian Duff (6ZYE3S7J62)` in the `brianduff` login keychain, for flunge iOS jobs (section M). Expires 2027-02-23.                                                                                                                                                                    |

### Linux hosts

| Host             | Hardware                                                                                   | Role                                                  | Worker slots               | Store cap | Worker data                             | Hub address in worker config | Buildkite agents               |
| ---------------- | ------------------------------------------------------------------------------------------ | ----------------------------------------------------- | -------------------------- | --------- | --------------------------------------- | ---------------------------- | ------------------------------ |
| `headcrash`      | Beelink SER (Ryzen AI 9 HX 470, 24 threads, ~61 GiB usable with a 512 MB UMA frame buffer) | Hub (system unit) + Linux worker + Prometheus/Grafana | 16                         | 150 GB    | `/mnt/ssd/nativelink-linux-worker/v1.8` | `127.0.0.1`                  | `headcrash-1`, `headcrash-2`   |
| `empiricist`     | Beelink SER (AMD), 57 GiB                                                                  | Linux worker + agents                                 | 20                         | 150 GB    | `~/nativelink/worker-v1.8`              | `rbe.local`                  | `empiricist-1`, `empiricist-2` |
| `zoologist`      | Intel NUC11PAHi5, 14 GiB                                                                   | Linux worker + agent                                  | 3                          | 150 GB    | `~/nativelink/worker-v1.8`              | `rbe.local`                  | `zoologist-1`                  |
| `diziet`         | Intel NUC11PAHi5                                                                           | Linux worker + agent                                  | 3                          | 150 GB    | `~/nativelink/worker-v1.8`              | `rbe.local`                  | `diziet-1`                     |
| `ethicsgradient` | Beelink SER (AMD), 4 TB                                                                    | Being onboarded (2026-12-09): Linux worker + agents   | 24 (J14 36G/40G exception) | 150 GB    | to be chosen (F7)                       | `rbe.local`                  | 6 (`spawn=6`; agent 28G/32G)   |

Common to every local Linux host (`beelink-ser`, `nuc11`):

| Item              | Value                                                                                                                                                                                                                                                 |
| ----------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| OS                | Ubuntu Server 26.04 LTS, no desktop, `America/Los_Angeles`, `LANG=en_US.UTF-8`.                                                                                                                                                                       |
| Account           | `bduff` (login user, owns the NativeLink worker as a systemd **user** unit with lingering enabled). Buildkite runs as `buildkite-agent` (system unit).                                                                                                |
| Firmware          | AC power restore set to **Power On** (not Last State); no BMC, so this can only be set at the machine.                                                                                                                                                |
| Buildkite         | Agent 3.127.1 from apt, held. `queue=bazel-any,os=linux,arch=amd64`. Hook `/etc/buildkite-agent/hooks/environment` exports `CI_BAZEL_REMOTE_EXECUTOR="grpc://rbe.local:50051"`.                                                                       |
| NativeLink worker | `~/nativelink/nativelink`, `nativelink 1.8.6+spinyfin.c19612069f4c`, user unit `nativelink-worker.service` plus a `90-release.conf` drop-in written by the release pipeline. Every action runs through `~/nativelink/action-sandbox.sh` (bubblewrap). |
| CI paths          | `/mnt/ssd/bazel/{output_base,disk_cache,repo_cache}` (`.ci.linux.startup.bazelrc`, `.ci.bazelrc`), on an ext4 filesystem mounted `nofail`.                                                                                                            |
| Monitoring        | Beszel agent (system unit) on the Tailscale address, port 45876. node_exporter on the Tailscale address, port 9100.                                                                                                                                   |

Azure Spot Linux worker hosts (`azure-spot`, remote-execution worker only):

| Host      | Hardware                                                                                   | Role                                                                | Worker slots                      | Local CAS cap (`max_bytes`)                                                                     | Worker data                                   | Hub address in worker config                    | Buildkite agents |
| --------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------- | --------------------------------- | ----------------------------------------------------------------------------------------------- | --------------------------------------------- | ----------------------------------------------- | ---------------- |
| `horza`   | Azure Spot `Standard_F32ads_v7` (32 vCPUs, 128 GiB RAM, 4 × 880 GiB disposable local NVMe) | Planned first cloud Linux worker (gated on verified test-only pool) | 32 (`MemoryHigh=112G`/`Max=120G`) | Provisional 450 GiB (`483183820800` B); start at 240 GiB (`257698037760` B) on non-reflink ext4 | `/mnt/ephemeral/nativelink-linux-worker/v1.8` | Private endpoint (`rbe.dubh.org` via Tailscale) | none             |
| `balveda` | Azure Spot `Standard_F32ads_v7` (32 vCPUs, 128 GiB RAM, 4 × 880 GiB disposable local NVMe) | Planned second cloud Linux worker (only after `horza` L10)          | 32 (`MemoryHigh=112G`/`Max=120G`) | Provisional 450 GiB (`483183820800` B); start at 240 GiB (`257698037760` B) on non-reflink ext4 | `/mnt/ephemeral/nativelink-linux-worker/v1.8` | Private endpoint (`rbe.dubh.org` via Tailscale) | none             |

Azure Spot boundaries:

- **Worker-only, one resource group per VM.** A16–A20 create each VM in the "Boss" subscription, E10 pauses and restarts it, and N10 deletes it. Each VM has Ubuntu Server 26.04 LTS (`x86_64`), Spot eviction policy **`Deallocate`** (preserving the persistent OS disk across eviction while discarding the local NVMe disks), no inbound NSG rule from the internet, no Azure Managed Identity, and SSH key access for `bduff` over Tailscale only. Never install or register `buildkite-agent` on a Spot VM (a preemption mid-job fails the Buildkite step outright), never place GitHub push keys or Buildkite tokens on it, and never add a Spot VM to `release/hosts.json`'s static `hosts` list, `NATIVELINK_DEPLOY_KNOWN_HOSTS`, `NL_HEALTH_EXPECTED_WORKERS`, or production agents' `CI_LINUX_SANDBOX_STATUS_URLS`:
  - **Source-verified `release/hosts.json` rollout block (`mono#5371`):** `nativelink/release/controller.py` queries every `hosts.json` entry over SSH (`installed_version` under `--ci-policy` and `annotate_installed_slots`), enforces exact set equality between connected non-draining `MAIN_SCHEDULER` workers and `hosts.json` in `fleet_ready` (before staging, before preflight, and again before draining each individual host), and runs SSH `stage` plus `preflight` across every listed host before draining any worker. A single offline or deallocated Spot VM in `hosts.json` aborts worker rollouts for the entire macOS and on-premises Linux fleet, and `worker_policy.py` increments `automatic-workers.json` `failures` before launching `controller.py` (`FAILURE_LIMIT = 2`), halting all automatic worker rollouts after two failed attempts (`nl-worker-rollout-failed`). In addition, `prometheus/validate.py` requires static `node` scrape targets in `prometheus.yml` to match the static `hosts` list 1:1; Spot targets belong in the separate `node-ephemeral` job, which must match `ephemeral_hosts`, and including an interruptible VM in `NL_HEALTH_EXPECTED_WORKERS` or `CI_LINUX_SANDBOX_STATUS_URLS` fails `hub-health.sh` or `linux-sandbox-drift.py` whenever the VM is evicted.
- **Persistent config vs disposable local SSD, and provisional 450 GiB CAS cap (`mono#5371`).** Binaries, `worker.json5`, `action-sandbox.sh`, systemd units, `/etc/nativelink-ephemeral.conf`, `/usr/local/sbin/nativelink-ephemeral-init`, and Tailscale state live on the persistent OS disk. Only `/mnt/ephemeral/nativelink-linux-worker/v1.8/{content,tmp,work}` (and NativeLink's `<content_path>.exec` sibling) live on one of the four 880 GiB disposable NVMe disks. `nativelink-ephemeral.service` identifies that disk by Azure ephemeral identity on every boot/reallocation, formats it `ext4` (`-m 0 -O large_dir -L nl_ephemeral`), and writes `.ready`; `nativelink-worker.service` fails closed with exit `78` (`RestartPreventExitStatus=78`) against an unmounted `0555` `/mnt/ephemeral` root if initialization fails.
  - **Source-verified `<content_path>.exec` non-reflink disk exhaustion risk (`mono#5371`):** In NativeLink v1.8.6 `FilesystemStore` ([`filesystem_store.rs`](https://github.com/spinyfin/nativelink/blob/c64e4bb75ff38473caa4fcf2467885e123a1d6a7/nativelink-store/src/filesystem_store.rs) in the `spinyfin/nativelink` fork; `stale-entry-recovery` in [Version and fork changes](../README.md#version-and-fork-changes)), primary blobs in `<data>/content` are stored `0o444` and tracked by `evicting_map` against `eviction_policy.max_bytes`, whereas every executable action input (`+x`) is materialized into `<data>/content.exec` via `std::fs::copy` + `chmod 0o555`. `<data>/content.exec` is invisible to `max_bytes` and deleted only when its primary digest is evicted (`ExecutableVariantRemover`), bounding store usage to `2 * max_bytes` in the worst case. Unlike macOS APFS (`clonefile(2)`) or Copy-on-Write reflink filesystems (`xfs -m reflink=1`), **`ext4` has no reflink support**, so `std::fs::copy` allocates full separate physical blocks for every `.exec` copy. On one 880 GiB temporary disk (~860 GiB usable `ext4 -m 0`), the proposed **450 GiB (`483,183,820,800` B) CAS cap is provisional**: `450 GiB content + ~32 GiB work + ~4 GiB tmp = 486 GiB` leaves only ~374 GiB for both `content.exec` and free headroom, exhausting the temporary disk (`ENOSPC` / `os error 28`) once uncounted executable copies exceed ~374 GiB (~83% of a 450 GiB cache). J21 therefore defaults non-reflink `ext4` to a fail-safe **`240 GiB` (`257,698,037,760` B)** cap (`2 * 240 GiB + 36 GiB = 516 GiB <= ~860 GiB`) and blocks unacknowledged higher caps until `content.exec / content` is measured under soak or `/mnt/ephemeral` uses verified CoW reflinks.
- **Test-only routing is the fork's `spot_spillover` policy, on the same scheduler and port.** A Spot worker registers with `MAIN_SCHEDULER` on `:50061` like every other worker. What keeps it test-only is the hub's `spot_spillover` setting ([fork PR 6](https://github.com/spinyfin/nativelink/pull/6), commit `466e6c9d54ef`; [reference](https://github.com/spinyfin/nativelink/blob/466e6c9d54ef509e215096850c05ef3233b975b8/web/apps/docs/content/docs/configuration/platform-properties.mdx)) together with exact `worker_tier` and `worker-host` values:
  - Only an action whose Bazel request metadata says `TestRunner`, that asks for `OSFamily=linux`, and that carries no local pin can run on Spot. Compiles never run there, even when pinned to the Spot host. A caller cannot claim eligibility through its own properties.
  - Eligible tests go to local workers first and reach Spot only when every eligible local worker is full.
  - While spillover is off, a connected Spot worker stays registered but receives nothing, **including probes**. Without a `spot_spillover` setting the hub refuses any `worker_tier=spot` worker.
  - With `quarantine_on_connect: true`, every connect, reconnect and replacement VM starts quarantined. A quarantined host accepts only an eligible Linux test pinned to its exact `worker-host`, until someone releases it.
- **Order.** Create and verify the VM (A16–A20) → connectivity (E8) and sustained upload (E9) → pause until the hub release is deployed (E10) → admission gate and first connect (J24) → turn spillover on (J26) → pinned test probe (J25) → release quarantine (J27). Repeat the probe and release after **every** reconnect: a planned restart (L7, L9), an eviction (L8) and a hub restart. Bring `horza` through L10 before creating `balveda`.
- **Not deployed yet.** The fork pin in `nativelink/build-worker.sh`, `nativelink/hub.json5` and the worker configs do not carry this policy at the time of writing. A15 lists what must be merged and deployed before J20; J20 and J24 refuse until it is. Creating the VM and running E8 and E9 do not have to wait for it.

---

## A. At the machine

- [ ] Prepare the laptop and the existing fleet access {#a0 who=laptop}

  On the laptop, have Homebrew, `ssh`, `ssh-copy-id`, `gh`, the Buildkite CLI `bk`, `jq`, Python 3, and Bazel available. Sign in to GitHub and Buildkite with access to the mono pipeline, artifacts, agent tokens and secrets. Keep a main checkout of mono on the laptop. The public HTTPS bootstrap checkout needs no host GitHub credential. The hub must already serve `rbe.local` on the wired LAN and `rbe.dubh.org` on the tailnet; this is worker onboarding, not hub creation.

  ```sh
  set -euo pipefail
  for tool in ssh ssh-copy-id gh bk jq python3 bazel; do command -v "$tool" || exit 1; done
  test -f ~/.ssh/home_id_ed25519 && test -f ~/.ssh/home_id_ed25519.pub
  ssh-add ~/.ssh/home_id_ed25519
  gh auth status
  bk api / | jq '{slug, name}'
  ssh anaplian 'hostname; test -d /Applications/Xcode-27.2.0.app'
  ssh headcrash 'hostname'
  ```

  Source-host copies below run from this laptop (or from an explicitly forwarded `ssh -A` session), never with an assumed private key on the new host. Use a reachable source other than the host being onboarded; for Linux Beszel use empiricist while diziet is offline. Keep credentials on the laptop and transfer only the required artifact or public key.

### macOS

- [ ] Run Setup Assistant with these answers {#a1 who=at-mac hosts=mac}
  - No Migration Assistant, no restore.
  - Apple Account: **Set Up Later**. No account signed in keeps iCloud, Photos and their indexing daemons idle.
  - Computer account: full name Brian Duff, account name `brianduff`, exactly.
  - FileVault: leave it **off**. Automatic login cannot be enabled while it is on.
  - Decline Siri, Apple Intelligence, Screen Time and analytics sharing.
- [ ] Plug in wired Ethernet {#a2 who=at-mac hosts=mac}

  On the hub's subnet (192.168.4.0/22). Workers find the hub as `rbe.local`, which only resolves on that LAN. A USB Ethernet adapter works (gravitas was first set up on one, `en10`); C6 handles it.

- [ ] Plug in the external build disk, if this Mac gets one {#a3 who=at-mac hosts=mac}

  Every M4 mini in this fleet uses an external SSD for `/Volumes/ssd`. A Mac with an internal disk under about 450 GB also needs external storage for the CI output bases (section F4; `disk-budget.md`, "Close the shortfalls"). Use a USB/Thunderbolt SSD of at least 200 GB.

- [ ] Name the machine {#a4 who=at-mac hosts=mac}

  System Settings › General › About › Name: `<host>`. The Bonjour name follows after the restart in A6.

- [ ] Turn on Remote Login and Screen Sharing {#a5 who=at-mac hosts=mac}

  System Settings › General › Sharing:
  - **Remote Login** on. Click ⓘ and turn on **Allow full disk access for remote users**. Without it SSH sessions cannot read an external SSD or check privacy grants.
  - **Screen Sharing** on, so the privacy grants in sections I and J can be clicked from your laptop.

- [ ] Restart the Mac {#a6 who=at-mac hosts=mac}

  After A4 and A5. Until then `<host>.local` does not resolve from the laptop.

### Linux

- [ ] Check the Azure subscription, Spot quota and existing resources (read-only) {#a16 who=laptop hosts=azure-spot}

  A16–A20 create this host's VM. They need the Azure CLI (`brew install azure-cli`, then `az login`) and Tailscale signed in on the laptop. Every command names the subscription **"Boss"** itself, because the laptop's default subscription is a different one with only 3 Spot vCPUs. Never rely on `az account set`. One `Standard_F32ads_v7` uses the whole approved Spot quota of 32 vCPUs, so a second VM (`balveda`) needs the quota raised to 64 first; A16 stops until then. To change the size of a VM that already exists, follow N11.

  **Order for the first VM.** The hub release that the worker needs is not required to create the VM or test its network:

  1. A16–A20: create the VM, join Tailscale and verify it.
  2. A15, then B7, B3, B4, E5, E6 and E3: SSH access, setup `sudo` and the tailnet settings. A15's release prerequisites do not have to be deployed yet.
  3. E8 and E9: hub connectivity and sustained upload.
  4. E10: deallocate the VM. Once A15's release prerequisites are deployed, start it again and continue from C22. They block J20 and everything after it.

  This step changes nothing in Azure. It prints the subscription, the Spot vCPU limit and usage, and whether this host's VM or resource group already exists. Stop on any `STOP` line and find out why before continuing. A group left behind by a failed A18 is reported here too; in that case go back to A18, which can be run again.

  ```sh
  HOST='<host>' python3 - <<'PY'
  import json, os, re, subprocess, sys
  SUB, REGION, SIZE, IMAGE = 'Boss', 'eastus', 'Standard_F32ads_v7', 'Canonical:ubuntu-26_04-lts:server:latest'
  host = os.environ['HOST']
  assert re.fullmatch(r'[a-z]+', host), f'{host!r} must be lowercase letters only (A15)'
  group = f'ci-spot-{host}'

  def az(*args):
      run = subprocess.run(['az', *args, '--subscription', SUB, '--only-show-errors', '-o', 'json'], stdout=subprocess.PIPE, text=True)
      if run.returncode:
          sys.exit(f'STOP: az {" ".join(args[:3])} failed (exit {run.returncode})')
      return json.loads(run.stdout) if run.stdout.strip() else None

  problems = []
  account = az('account', 'show')
  print(f"Subscription: {account['name']} ({account['id']}), {account['state']}")
  if account['name'] != SUB or account['state'] != 'Enabled':
      problems.append(f'expected the enabled subscription {SUB!r}')
  usage = [u for u in az('vm', 'list-usage', '--location', REGION) if u['name']['value'] == 'lowPriorityCores']
  if len(usage) != 1:
      problems.append('no single Spot vCPU quota entry (lowPriorityCores) found')
  else:
      limit, used = int(usage[0]['limit']), int(usage[0]['currentValue'])
      print(f'Spot vCPUs in {REGION}: {used} used of {limit} (32 approved; one VM needs 32)')
      if limit < 32:
          problems.append(f'Spot vCPU limit is {limit}, expected the approved 32')
      if limit - used < 32:
          problems.append(f'only {limit - used} Spot vCPUs free, one VM needs 32')
  skus = [s for s in az('vm', 'list-skus', '--location', REGION, '--size', SIZE) if s['name'] == SIZE]
  print(f'{SIZE} offered in {REGION}: {bool(skus)}')
  if not skus or any(r.get('type') == 'Location' for s in skus for r in s.get('restrictions') or []):
      problems.append(f'{SIZE} is not available to this subscription in {REGION}')
  image = az('vm', 'image', 'show', '--location', REGION, '--urn', IMAGE)
  print(f"Image: {image['id'].split('/Publishers/')[-1]} ({image['architecture']})")
  if image['architecture'] != 'x64':
      problems.append('image is not x86_64')
  if az('group', 'exists', '--name', group):
      problems.append(f'resource group {group} already exists')
  else:
      print(f'Resource group {group}: does not exist')
  vms = [(v['name'], v['resourceGroup']) for v in az('vm', 'list')]
  print(f'VMs in the subscription: {vms or "none"}')
  if host in [name for name, _ in vms]:
      problems.append(f'a VM named {host} already exists')
  for problem in problems:
      print('STOP:', problem)
  if problems:
      sys.exit(1)
  print('AZURE_PREFLIGHT_OK', host)
  PY
  ```

- [ ] Create `<host>`'s resource group and its cost alert {#a17 who=laptop hosts=azure-spot}

  Everything for `<host>` lives in its own resource group, `ci-spot-<host>`, so it can be deleted without touching the other Spot VM. The group and the budget cost nothing.

  **A budget alert does not stop spending.** Azure keeps running, and charging for, everything after the budget is exceeded. Cost data arrives 8–24 hours late and budgets are evaluated about once a day, so the email can be more than a day behind. Only E10 (deallocate) or N10 (teardown) stops the charges. The budget covers this host's group only; each VM gets its own.

  Fill in the monthly amount, in the subscription's billing currency, and the address to alert. Do not commit either. Emails go out at 50%, 80% and 100% of the amount. See Microsoft's [budget documentation](https://learn.microsoft.com/en-us/azure/cost-management-billing/costs/tutorial-acm-create-budgets).

  ```sh
  HOST='<host>' BUDGET_AMOUNT='' BUDGET_EMAIL='' python3 - <<'PY'
  import datetime, json, os, re, subprocess, sys
  SUB, REGION = 'Boss', 'eastus'
  host, amount, email = os.environ['HOST'], os.environ['BUDGET_AMOUNT'].strip(), os.environ['BUDGET_EMAIL'].strip()
  assert re.fullmatch(r'[a-z]+', host), f'bad host name {host!r}'
  if not re.fullmatch(r'[1-9][0-9]*', amount) or not re.fullmatch(r'[^@\s]+@[^@\s]+\.[^@\s]+', email):
      sys.exit('STOP: set BUDGET_AMOUNT (whole number) and BUDGET_EMAIL first; nothing was created')
  group, budget = f'ci-spot-{host}', f'ci-spot-{host}-monthly'

  def az(*args, missing_ok=False):
      run = subprocess.run(['az', *args, '--subscription', SUB, '--only-show-errors', '-o', 'json'], stdout=subprocess.PIPE, text=True)
      if missing_ok and run.returncode == 3:  # the CLI's "not found" exit code
          return None
      if run.returncode:
          sys.exit(f'STOP: az {" ".join(args[:3])} failed (exit {run.returncode})')
      return json.loads(run.stdout) if run.stdout.strip() else None

  if az('group', 'exists', '--name', group):
      if (az('group', 'show', '--name', group).get('tags') or {}).get('ci-host') != host:
          sys.exit(f'STOP: {group} exists but is not tagged ci-host={host}; it was not made by this runbook')
  else:
      az('group', 'create', '--name', group, '--location', REGION, '--tags', 'purpose=ci-spot-worker', f'ci-host={host}')
  where = ('--resource-group', group, '--budget-name', budget)
  if az('consumption', 'budget', 'show-with-rg', *where, missing_ok=True) is None:
      start = datetime.datetime.now(datetime.timezone.utc).strftime('%Y-%m-01T00:00:00Z')
      alerts = {f'actual{pct}': {'enabled': True, 'operator': 'GreaterThanOrEqualTo', 'threshold': pct, 'contact-emails': [email]} for pct in (50, 80, 100)}
      az('consumption', 'budget', 'create-with-rg', *where, '--amount', amount, '--category', 'Cost', '--time-grain', 'Monthly',
         '--time-period', json.dumps({'start-date': start}), '--notifications', json.dumps(alerts))
  made = az('consumption', 'budget', 'show-with-rg', *where)
  alerts = [n for n in (made.get('notifications') or {}).values() if n['enabled'] and email in n['contactEmails']]
  if float(made['amount']) != float(amount) or not alerts:
      sys.exit(f'STOP: {budget} exists with a different amount or address; delete it with "az consumption budget delete-with-rg --subscription {SUB} -g {group} --budget-name {budget}" and run this again')
  print(f'BUDGET_ALERT_OK {budget}: {len(alerts)} email alerts. This does not stop spending.')
  PY
  ```

- [ ] Review the plan, get approval, then create the VM {#a18 who=laptop hosts=azure-spot}

  **This is the first step that costs money, and creating each VM needs the repo owner's approval.** Run it once as it stands: it prints the exact commands and stops without changing anything. When the plan is approved, put the phrase it prints in `CONFIRM` and run it again. Create `horza` first. `balveda`'s phrase also states that `horza` has passed its soak (L10).

  Current prices: [Linux VMs](https://azure.microsoft.com/en-us/pricing/details/virtual-machines/linux/) (East US, `F32ads v7`, Spot column), [managed disks](https://azure.microsoft.com/en-us/pricing/details/managed-disks/), [public IPs](https://azure.microsoft.com/en-us/pricing/details/ip-addresses/), [bandwidth](https://azure.microsoft.com/en-us/pricing/details/bandwidth/). On 2026-12-26 the VM on Spot was about USD 0.51/hour (about USD 375/month if left running all the time). The disk was about USD 9.60/month and the public IP USD 0.005/hour, about USD 13/month while the VM is deallocated. Spot prices move: `--max-price -1` accepts up to the pay-as-you-go price rather than evicting the VM over price.

  Why the network is built this way:

  - **Explicit outbound.** Azure's implicit outbound access is not a supported path to depend on, and new networks default to having none. The subnet turns it off, and the VM gets its own Standard static public IP for outbound traffic ([Microsoft's list of explicit methods](https://learn.microsoft.com/en-us/azure/virtual-network/ip-services/default-outbound-access)).
  - **Direct Tailscale.** That address maps one-to-one to the VM, so Tailscale can normally open a direct connection from the inside, with no inbound rule. A NAT gateway would hide the address too, but it varies the source port per destination, which tends to force Tailscale onto its slower relays, and it costs more. E9 fails if the path is relayed.
  - **Nothing inbound from the internet.** A public IP is not an open port. The security group has no allow rules of its own, so Azure's default `DenyAllInBound` drops everything the VM did not start. Do not add an SSH rule, even briefly; A19 does not need one.

  If creation stops part-way, for example because Azure has no Spot capacity, fix the cause and run this again. Otherwise run N10: the public IP is charged even without a VM.

  ```sh
  HOST='<host>' CONFIRM='' python3 - <<'PY'
  import json, os, re, shlex, subprocess, sys
  from pathlib import Path
  SUB, REGION, SIZE, IMAGE = 'Boss', 'eastus', 'Standard_F32ads_v7', 'Canonical:ubuntu-26_04-lts:server:latest'
  host = os.environ['HOST']
  assert re.fullmatch(r'[a-z]+', host), f'bad host name {host!r}'
  group = f'ci-spot-{host}'
  key = Path.home() / '.ssh/home_id_ed25519.pub'
  assert key.read_text().startswith('ssh-ed25519 '), f'{key} is not an ed25519 public key'
  phrase = f'create {host}' + ('' if host == 'horza' else ' after horza passed L10')

  def az(*args, missing_ok=False):
      run = subprocess.run(['az', *args, '--subscription', SUB, '--only-show-errors', '-o', 'json'], stdout=subprocess.PIPE, text=True)
      if missing_ok and run.returncode == 3:  # the CLI's "not found" exit code
          return None
      if run.returncode:
          sys.exit(f'STOP: az {" ".join(args[:3])} failed (exit {run.returncode})')
      return json.loads(run.stdout) if run.stdout.strip() else None

  tags = ('--tags', 'purpose=ci-spot-worker', f'ci-host={host}')
  at = ('--resource-group', group, '--location', REGION)
  plan = [
      ('network', 'nsg', 'create', *at, '--name', f'{host}-nsg', *tags),
      ('network', 'vnet', 'create', *at, '--name', f'{host}-vnet', '--address-prefixes', '10.90.0.0/24', *tags),
      ('network', 'vnet', 'subnet', 'create', '--resource-group', group, '--vnet-name', f'{host}-vnet', '--name', 'worker',
       '--address-prefixes', '10.90.0.0/27', '--network-security-group', f'{host}-nsg', '--default-outbound', 'false'),
      ('network', 'public-ip', 'create', *at, '--name', f'{host}-ip', '--sku', 'Standard', '--allocation-method', 'Static', '--version', 'IPv4', *tags),
      ('network', 'nic', 'create', *at, '--name', f'{host}-nic', '--vnet-name', f'{host}-vnet', '--subnet', 'worker',
       '--network-security-group', f'{host}-nsg', '--public-ip-address', f'{host}-ip', *tags),
      ('vm', 'create', *at, '--name', host, '--computer-name', host, '--size', SIZE, '--image', IMAGE,
       '--priority', 'Spot', '--eviction-policy', 'Deallocate', '--disk-controller-type', 'NVMe', '--max-price', '-1', '--nics', f'{host}-nic',
       '--admin-username', 'bduff', '--authentication-type', 'ssh', '--ssh-key-values', str(key),
       '--os-disk-name', f'{host}-os', '--os-disk-size-gb', '128', '--storage-sku', 'StandardSSD_LRS', '--os-disk-delete-option', 'Delete', *tags),
  ]
  print(f'Will create in subscription {SUB}, region {REGION}, resource group {group}:')
  print(f'  - VM {host}: {SIZE}, Ubuntu Server 26.04 LTS x86_64, Spot, evicted by Deallocate, NVMe disk controller, no managed identity')
  print(f'  - 128 GiB Standard SSD OS disk {host}-os, Standard static public IP {host}-ip')
  print(f'  - security group with no inbound allow rules, network and network interface (no charge)')
  for command in plan:
      print('  az', shlex.join([*command, '--subscription', SUB]))
  print('Prices: https://azure.microsoft.com/en-us/pricing/details/virtual-machines/linux/')
  if os.environ['CONFIRM'] != phrase:
      sys.exit(f"NOT CONFIRMED, nothing was created. With the repo owner's approval, set CONFIRM='{phrase}' and run this again.")
  if az('account', 'show')['name'] != SUB:
      sys.exit(f'STOP: wrong subscription, expected {SUB}')
  if not az('group', 'exists', '--name', group) or (az('group', 'show', '--name', group).get('tags') or {}).get('ci-host') != host:
      sys.exit(f'STOP: {group} from A17 is missing or not tagged for {host}')
  if az('consumption', 'budget', 'show-with-rg', '--resource-group', group, '--budget-name', f'{group}-monthly', missing_ok=True) is None:
      sys.exit('STOP: the cost alert from A17 is missing')
  if az('vm', 'list', '--resource-group', group):
      sys.exit(f'STOP: {group} already has a VM; continue with A19 or A20')
  for command in plan:
      print('Running: az', ' '.join(command[:4]), flush=True)
      az(*command)
  print('AZURE_VM_CREATED', host)
  PY
  ```

- [ ] Join `<host>` to Tailscale without opening SSH {#a19 who=laptop hosts=azure-spot}

  The VM accepts nothing from the internet, so the first login does not use SSH. Azure's [Run Command](https://learn.microsoft.com/en-us/azure/virtual-machines/linux/run-command) passes a script through Azure's own management service to the agent already in the VM, which makes only outbound connections. The script installs Tailscale and starts `tailscale up`, which prints a one-time login link. You approve that link in the browser as yourself, so there is **no auth key** to leak through custom data, shell history, logs or this repository.

  The link only adds this machine, and only once approved. Still, do not paste it into a PR or a log. Run Command can take a few minutes. If the link expires, run the block again; it says `ALREADY_JOINED` when there is nothing to do.

  ```sh
  HOST='<host>' python3 - <<'PY'
  import json, os, re, subprocess, sys
  host = os.environ['HOST']
  assert re.fullmatch(r'[a-z]+', host), f'bad host name {host!r}'
  GUEST = r'''
  set -eu
  cloud-init status --wait >/dev/null || test $? -eq 2
  if ! command -v tailscale >/dev/null; then
    curl -fsSL https://tailscale.com/install.sh -o /tmp/tailscale-install.sh
    sh /tmp/tailscale-install.sh >/dev/null
  fi
  state() { tailscale status --json 2>/dev/null | python3 -c 'import json, sys; s = json.load(sys.stdin); print(s["BackendState"], s.get("AuthURL") or "-")'; }
  ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
  case "$(state)" in "Running "*) echo ALREADY_JOINED; exit 0;; esac
  systemctl stop tailscale-first-login 2>/dev/null || true
  systemd-run --quiet --collect --unit=tailscale-first-login tailscale up --hostname=@HOST@ --operator=bduff --timeout=30m
  tries=0
  while [ "$tries" -lt 60 ]; do
    now=$(state || true)
    case "$now" in *" https://"*) echo "LOGIN_URL ${now#* }"; exit 0;; esac
    tries=$((tries + 1)); sleep 2
  done
  echo NO_LOGIN_URL; exit 1
  '''.replace('@HOST@', host)
  run = subprocess.run(['az', 'vm', 'run-command', 'invoke', '--resource-group', f'ci-spot-{host}', '--name', host,
                        '--command-id', 'RunShellScript', '--scripts', GUEST,
                        '--subscription', 'Boss', '--only-show-errors', '-o', 'json'], stdout=subprocess.PIPE, text=True)
  if run.returncode:
      sys.exit(f'STOP: Run Command failed (exit {run.returncode})')
  output = '\n'.join(v.get('message') or '' for v in json.loads(run.stdout)['value'])
  fingerprint = re.search(r'SHA256:\S+', output)
  link = re.search(r'^LOGIN_URL (https://login\.tailscale\.com/\S+)$', output, re.MULTILINE)
  if not fingerprint or not (link or re.search(r'^ALREADY_JOINED$', output, re.MULTILINE)):
      sys.exit(f'STOP: no Tailscale login link came back:\n{output}')
  print('SSH host key of the VM:', fingerprint.group(0))
  print(f'Open this link and approve {host}: {link.group(1)}' if link else f'TAILNET_ALREADY_JOINED {host}')
  PY
  ```

  After approving, connect from the laptop over Tailscale. At the first-connection prompt, compare the fingerprint with the one printed above before answering `yes`.

  ```sh
  tailscale ping --c 5 <host>
  ssh -i ~/.ssh/home_id_ed25519 bduff@<host> hostname
  ```

- [ ] Verify the new VM against the contract {#a20 who=laptop hosts=azure-spot}

  Compares what Azure actually created with A15's contract, checks from the laptop that SSH works over Tailscale, and checks that SSH does not answer on the public address. Every mismatch is printed and fails the step. Do not continue past a `MISMATCH`: size, Spot priority, eviction policy and image cannot be corrected here, so use N10 and create the VM again.

  ```sh
  HOST='<host>' python3 - <<'PY'
  import json, os, re, socket, subprocess, sys
  from pathlib import Path
  SUB, host = 'Boss', os.environ['HOST']
  assert re.fullmatch(r'[a-z]+', host), f'bad host name {host!r}'
  group = f'ci-spot-{host}'

  def az(*args):
      run = subprocess.run(['az', *args, '--resource-group', group, '--subscription', SUB, '--only-show-errors', '-o', 'json'], stdout=subprocess.PIPE, text=True)
      if run.returncode:
          sys.exit(f'STOP: az {" ".join(args[:3])} failed (exit {run.returncode})')
      return json.loads(run.stdout)

  def name(ref):
      return ref['id'].rsplit('/', 1)[-1] if ref else None

  bad = []
  def check(what, got, want):
      print(f'{what}: {got}')
      if got != want:
          bad.append(f'{what}: got {got!r}, want {want!r}')

  vm = az('vm', 'show', '--name', host)
  image, login = vm['storageProfile']['imageReference'], vm['osProfile']
  check('region', vm['location'], 'eastus')
  check('size', vm['hardwareProfile']['vmSize'], 'Standard_F32ads_v7')
  check('disk controller', vm['storageProfile'].get('diskControllerType'), 'NVMe')
  check('priority', vm.get('priority'), 'Spot')
  check('eviction policy', vm.get('evictionPolicy'), 'Deallocate')
  check('image', [image.get('publisher'), image.get('offer'), image.get('sku')], ['Canonical', 'ubuntu-26_04-lts', 'server'])
  check('managed identity', vm.get('identity'), None)
  check('hostname', login['computerName'], host)
  check('login user', login['adminUsername'], 'bduff')
  check('password login disabled', login['linuxConfiguration']['disablePasswordAuthentication'], True)
  key = (Path.home() / '.ssh/home_id_ed25519.pub').read_text().split()[:2]
  check('only the expected SSH key', [k['keyData'].split()[:2] for k in login['linuxConfiguration']['ssh']['publicKeys']] == [key], True)
  check('network interfaces', [name(n) for n in vm['networkProfile']['networkInterfaces']], [f'{host}-nic'])
  nic = az('network', 'nic', 'show', '--name', f'{host}-nic')
  check('interface security group', name(nic.get('networkSecurityGroup')), f'{host}-nsg')
  check('public addresses', [name(c.get('publicIPAddress')) for c in nic['ipConfigurations']], [f'{host}-ip'])
  subnet = az('network', 'vnet', 'subnet', 'show', '--vnet-name', f'{host}-vnet', '--name', 'worker')
  check('subnet security group', name(subnet.get('networkSecurityGroup')), f'{host}-nsg')
  check('default outbound access', subnet.get('defaultOutboundAccess'), False)
  nsg = az('network', 'nsg', 'show', '--name', f'{host}-nsg')
  check('inbound allow rules', [r['name'] for r in nsg['securityRules'] if r['direction'] == 'Inbound' and r['access'] == 'Allow'], [])
  check('default inbound deny', any(r['name'] == 'DenyAllInBound' and r['access'] == 'Deny' for r in nsg['defaultSecurityRules']), True)
  address = az('network', 'public-ip', 'show', '--name', f'{host}-ip')
  check('public IP type', [address['sku']['name'], address['publicIPAllocationMethod']], ['Standard', 'Static'])

  peers = (json.loads(subprocess.check_output(['tailscale', 'status', '--json'], text=True)).get('Peer') or {}).values()
  check('online in Tailscale under this name', [p['Online'] for p in peers if p['DNSName'].split('.')[0] == host], [True])
  ssh = subprocess.run(['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', '-i', str(Path.home() / '.ssh/home_id_ed25519'), f'bduff@{host}', 'hostname'], stdout=subprocess.PIPE, text=True)
  check('SSH over Tailscale', ssh.stdout.strip(), host)
  try:
      socket.create_connection((address['ipAddress'], 22), timeout=5).close()
      answered = True
  except ConnectionRefusedError:  # the packet reached the VM, so nothing filtered it
      answered = True
  except OSError:
      answered = False
  check('SSH port answers on the public address', answered, False)
  for problem in bad:
      print('MISMATCH', problem)
  if bad:
      sys.exit(1)
  print('AZURE_VM_CONTRACT_OK', host)
  PY
  ```

- [ ] Confirm the Azure Spot VM contract, release prerequisites and single-then-dual rollout order {#a15 who=laptop hosts=azure-spot}

  Requires the VM created in A16–A20. Do not change production repo configs here. Before connecting:

  1. **One then two VMs.** Onboard `horza` end-to-end first. Do not create `balveda` until `horza` completes J24–J27 and L7–L10 on the verified test-only route.
  2. **VM contract.** A18 creates the VM to this contract and A20 checks it. The VMs belong in the Azure subscription named **"Boss"**, in **East US** (`eastus`): `Standard_F32ads_v7` (32 vCPUs on 32 physical cores, 128 GiB RAM, four 880 GiB local ephemeral NVMe disks) with the NVMe disk controller (the only one this size offers), Ubuntu Server 26.04 LTS, Spot priority with eviction policy **`Deallocate`** (never `Delete`, which destroys the persistent OS disk on preemption), login user `bduff` with SSH public-key auth, no Azure Managed Identity, and no inbound NSG rule from the internet at any time. Azure CLI commands must select that subscription explicitly (for example `az ... --subscription "Boss"`): the CLI default on the laptop is a different subscription with only 3 Spot vCPUs, while `"Boss"` has 32 approved.
  3. **Single-word lowercase identity (`^[a-z]+$`), until mono#5401 is deployed.** `headcrash`'s deployed `worker-slots-exporter.py` parses each worker ID (`<host>-<uuid>`) with `^([a-z]+)-`. A hostname containing digits maps to `host="unknown"`, and a hyphenated prefix (`az-spot-1`, `az-spot-2`) collapses both workers onto `host="az"`. Keep `horza` and `balveda` (or, if provisioned under different names, update the `hosts:` front-matter keys to single-word `^[a-z]+$` names that do not collide with `release/hosts.json` before starting `runbooks:serve`), keeping each name identical across the guest hostname, `worker-host`, and `spot_hosts`. **This rule becomes unnecessary once [mono#5401](https://github.com/spinyfin/mono/pull/5401) is merged and its hub release is deployed on `headcrash`:** the exporter then reads the host from the exact `worker-host` property, so hyphenated names stay distinct. Merging alone is not enough. At that point drop the `^[a-z]+$` checks here and in C24, J21 and J24; the rule against colliding with `release/hosts.json` stays.
  4. **Release prerequisites, blocking J20 onwards.** All of these come from separate reviewed changes. They do not block creating the VM (A16–A20), E8, E9 or any other step before J20. Confirm each is merged **and deployed** before J20, and leave the VM deallocated (E10) while you wait; do not hand-edit any of them on a host:
     - Approved private connectivity and home-upload budget between Azure and `headcrash` (`mono#5371`; checked in E8 and E9), plus the Linux worker HTTP/2 keepalive parity it calls for.
     - `NATIVELINK_COMMIT` in `nativelink/build-worker.sh` is a fork commit that contains `466e6c9d54ef`, and the hub and every worker run that release. An older hub rejects the `spot_spillover` field.
     - Every static worker, Linux and macOS, registers `worker_tier=local`, `local_only=1` and its own non-empty `worker-host`. Roll this out before the hub gets `spot_spillover`.
     - `nativelink/hub.json5` declares `OSFamily`, `local_only`, `worker_tier` and `worker-host` as `exact`, and its `MAIN_SCHEDULER` simple scheduler has `spot_spillover` with `spot_hosts` listing the exact Spot `worker-host` names and `quarantine_on_connect: true`. `enabled` starts `false`. If it is bound to an environment variable, `release/hub.json` must render that variable; the hub rollout rejects unmanaged `hub.env` keys.
     - `release/hosts.json` lists this host in `ephemeral_hosts` (initially `horza` only; do not add `balveda` until L10) with `platform: "linux-x86_64"`, `tier: "spot"` and `slots: 32`, with the matching `node-ephemeral` target added to `prometheus/prometheus.yml` in the same change (`prometheus/validate.py` rejects a mismatch), and the approved `nativelink-hub-deploy` has rendered `NL_HEALTH_STATIC_WORKERS` and `NL_HEALTH_EPHEMERAL_WORKERS` (including this host) into `headcrash`'s deployed `hub.env`. Merging the entry selects a new NativeLink release (versioned by build number and commit), but the entry takes effect only after that hub rollout. Deploy the hub before reconnecting horza with 32 slots: the rendered `NL_HEALTH_EPHEMERAL_SPECS` must contain `horza:linux-x86_64:32`. If horza connects first while the hub still expects 8, hub health reports `Slot drift on ephemeral worker horza` and the exporter counts it as unexpected. J24 refuses to start the worker until the deployed identity list includes it; that identity check alone does not verify its slot count.
     - The worker renderer produces a Spot `worker.json5` with `worker_tier=spot`, `OSFamily=linux`, the exact `worker-host` and **no** `local_only`.
     - The routing attestation command defined in J24 exists on `main`.

  ```sh
  # Laptop: verify target identity before touching the VM
  HOST='<host>' REPO='<absolute-mono-checkout>' python3 - <<'PY'
  import json, os, re
  from pathlib import Path
  host = os.environ['HOST']
  repo = Path(os.environ['REPO'])
  assert re.fullmatch(r'[a-z]+', host), f'Spot worker hostname {host!r} must be lowercase letters only (^[a-z]+$) for worker-slots-exporter.py'
  fleet = {h['name'] for h in json.loads((repo / 'tools/remote-execution/nativelink/release/hosts.json').read_text())['hosts']}
  assert host not in fleet, f'{host!r} collides with release/hosts.json'
  print('IDENTITY_PRECHECK_OK', host)
  PY
  ```

- [ ] Set power-on after AC loss {#a8 who=at-mac hosts=beelink-ser,nuc11}

  The setting cannot be read or changed from the OS and no host has a management controller; after the 2026-08-23 power cut the Linux hosts stayed off for ten days because of it. Choose **Power On** (or **S0 State**), never **Last State**.

  | Board                                                     | Key at power-on | Menu path                                                                                                                                                                                                                                                                                                             |
  | --------------------------------------------------------- | --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
  | Beelink SER (`headcrash`, `empiricist`, `ethicsgradient`) | `Del` or `F7`   | **Restore on AC Power Loss** (older firmware: **State After G3**), under Advanced › ACPI Settings or Chipset › PCH/SoC Power Management, depending on generation → **Power On**. If the option is not shown, try `Ctrl+F1` on the setup screen to reveal advanced options (guess: not yet confirmed on this firmware) |
  | Intel NUC11 (`diziet`, `zoologist`)                       | `F2`            | Power › Secondary Power Settings (scroll down) › **After Power Failure** → **Power On**, `F10` to save                                                                                                                                                                                                                |

  Set on zoologist and diziet on 2026-12-07. Not yet confirmed on headcrash or empiricist: the option was not found on headcrash's newer firmware.

- [ ] Shrink the integrated GPU's reserved memory (AMD Beelink only) {#a9 who=at-mac hosts=beelink-ser}

  The Beelink SER ships reserving 32 GB of RAM for the iGPU, which a headless server never uses. Advanced › AMD CBS › NBIO Common Options › GFX Configuration › **UMA Frame Buffer Size** → 512M (anything from 512M to 2G is fine). On headcrash this raised usable memory from about 30 to about 61 GiB (2026-12-08); the memory budgets in J and the repo's `memory.conf` assume it. On empiricist it would recover a few GiB more and has not been done. While in setup, check that Secure Boot does not block the install (guess: may need to be off on a new Beelink; diziet and zoologist boot with it on).

- [ ] Install Ubuntu Server 26.04 LTS {#a10 who=at-mac hosts=beelink-ser,nuc11}

  No desktop, tick **Install OpenSSH server**, choose server name `<host>` and account `bduff` (with sudo), and use LVM on the boot disk. Install wired on the built-in port if possible. If installation used Wi-Fi or a removable network adapter, complete A13 at the console before leaving the machine. The worker and Buildkite agents in sections I and J must never run over Wi-Fi.

- [ ] Enable Linux mDNS before SSH setup {#a12 who=at-mac hosts=beelink-ser,nuc11}

  At the new machine's console, with working Internet access:

  ```sh
  sudo hostnamectl set-hostname <host>
  sudo apt-get update
  sudo apt-get install -y avahi-daemon libnss-mdns
  sudo systemctl enable --now avahi-daemon
  hostnamectl --static
  systemctl is-active ssh avahi-daemon
  ```

  From the laptop on the same LAN, confirm the returned address belongs to this machine before B1:

  ```sh
  dscacheutil -q host -a name <host>.local
  ping -c1 <host>.local
  ```

- [ ] Give the built-in network port an IPv4 address {#c12 who=at-mac hosts=beelink-ser,nuc11}

  Do this at the console while the installer connection still works. Replace the interface and MAC placeholders using `ip -br link`. This adds the built-in wired port, matched by its MAC, next to whatever the installer configured; it does not remove the installer's Wi-Fi or adapter entry (C20 does that, only after wired reachability is verified). `optional: true` stops boot from waiting for a lease on this port when the cable is unplugged. `netplan set` replaces an existing value as well as adding a missing one. If other definitions match this same Ethernet MAC, resolve them at the console before applying.

  ```sh
  ip -br link
  IFACE='<wired-interface>'
  MAC='<wired-MAC-address>'
  sudo netplan set "network.ethernets.$IFACE.match.macaddress=$MAC"
  sudo netplan set "network.ethernets.$IFACE.dhcp4=true"
  sudo netplan set "network.ethernets.$IFACE.optional=true"
  sudo netplan generate
  ```

  Apply it so a mistake rolls back. At the console, `netplan try` reverts on its own unless you press Enter within the timeout:

  ```sh
  sudo netplan try --timeout 120
  ```

  If you are applying over SSH instead, schedule the apply so the SSH reply returns before the network changes (there is no rollback, so keep the console reachable):

  ```sh
  sudo systemd-run --on-active=2 --unit=ci-netplan-apply netplan apply
  ```

  Print the resulting entry and addresses:

  ```sh
  sudo netplan get "ethernets.$IFACE"
  ip -br -4 addr
  ip -4 route show default
  ```

  Expect the wired port to have a `192.168.4.x/22` address and carry the default route. Keep any temporary adapter and the Wi-Fi entry until this succeeds.

- [ ] Note the second disk {#a11 who=at-mac hosts=beelink-ser,nuc11}

  If the machine has a second NVMe/SATA SSD, it becomes `/mnt/ssd` (F6). Do not use a USB disk for anything the worker or the hub writes.

- [ ] Establish wired Ethernet before handing off the console {#a13 who=at-mac hosts=beelink-ser,nuc11}

  Connect the built-in Ethernet port to the hub's LAN. If the installer used Wi-Fi or a USB adapter, complete C12 at the console, confirm the route below, run C20 to remove the installer's Wi-Fi entry, then disconnect Wi-Fi/the temporary adapter and repeat A12's laptop resolution check. Do not unplug the only working connection while depending on SSH to fix it. C11 later verifies this setup remotely.

  ```sh
  ip -br link
  ip -4 route show default
  ip -br -4 addr
  ```

  The default route must use wired Ethernet, with a `192.168.4.x/22` address on the hub's LAN, before B and before any I/J services start.

- [ ] Remove the installer's Wi-Fi configuration {#c20 who=at-mac hosts=beelink-ser,nuc11}

  Only after C12 and A13 showed the wired port carrying the default route. Skip if the install was wired and there is no `wifis` section in `sudo netplan get`. The guard refuses to continue while the default route is on a wireless port; the worker and agents must never run over Wi-Fi.

  ```sh
  DEF=$(ip -4 route show default | awk '{print $5; exit}')
  if [ -z "$DEF" ] || [ -d "/sys/class/net/$DEF/wireless" ]; then echo 'Default route is not on a wired port; stop'; exit 1; fi
  sudo netplan set 'network.wifis=null'
  sudo netplan apply
  for link in /sys/class/net/*; do
    if [ -d "$link/wireless" ]; then sudo ip link set "${link##*/}" down; fi
  done
  sudo netplan get
  ip -br -4 addr
  ip -4 route show default
  ```

- [ ] Join the tailnet at the console, if the laptop will be remote {#a14 who=at-mac hosts=beelink-ser,nuc11}

  Do this when the laptop is not on the hub's LAN, so B6 can reach the host by its tailnet name (MagicDNS) instead of `<host>.local`. It needs working Internet from A12/C12. The install script is the same one E5 uses and E5/E6 repeat harmlessly afterwards. The command prints a login URL; open it in the laptop browser and approve the machine. Skip it when the laptop is on the same LAN.

  ```sh
  command -v tailscale >/dev/null || { curl -fsSL https://tailscale.com/install.sh -o /tmp/tailscale-install.sh && sh /tmp/tailscale-install.sh; }
  sudo tailscale up --hostname=<host> --operator=bduff
  tailscale ip -4
  tailscale status
  ```

## B. SSH access and hand-off

- [ ] Add the host to your SSH config {#b1 who=laptop hosts=mac}

  Requires A4–A6 (name, Remote Login, restart). Keep this managed entry first so it wins over wildcard defaults. The account is `brianduff`, written literally; there is nothing to edit but the host name. L4 changes only this host's managed entry. For a Linux host use B6.

  ```sh
  HOST='<host>' python3 - <<'PY'
  import os
  from pathlib import Path
  host = os.environ['HOST']
  assert '<' not in host
  directory = Path.home() / '.ssh/config.d'
  directory.mkdir(parents=True, exist_ok=True)
  entry = directory / ('ci-' + host)
  entry.write_text(f'Host {host}\n  HostName {host}.local\n  User brianduff\n  IdentityFile ~/.ssh/home_id_ed25519\n  AddKeysToAgent yes\n  UseKeychain yes\n')
  entry.chmod(0o600)
  config = Path.home() / '.ssh/config'
  include = 'Include ~/.ssh/config.d/ci-*'
  lines = config.read_text().splitlines() if config.exists() else []
  config.write_text(include + '\n' + '\n'.join(line for line in lines if line.strip() != include) + '\n')
  config.chmod(0o600)
  print(entry.read_text())
  PY
  ssh -G <host> | grep -E '^(hostname|user|identityfile) '
  ```

- [ ] Add the host to your SSH config {#b6 who=laptop hosts=beelink-ser,nuc11}

  Requires A10 (OpenSSH and hostname), A12 (Avahi) and C12/A13 (wired reachability). The account is `bduff`, written literally. Choose the route in `ROUTE`: `lan` (laptop on the hub's LAN) writes `HostName <host>.local`; `tailnet` (laptop remote) writes no `HostName` line at all, because once the host has joined the tailnet (A14 at the console) MagicDNS resolves the bare name `<host>`, and the laptop must be on the same tailnet. L4 later drops the `.local` line the same way. Keep this managed entry first so it wins over wildcard defaults.

  ```sh
  HOST='<host>' ROUTE='lan' python3 - <<'PY'
  import os
  from pathlib import Path
  host, route = os.environ['HOST'], os.environ['ROUTE']
  assert '<' not in host and route in ('lan', 'tailnet')
  hostname = f'  HostName {host}.local\n' if route == 'lan' else ''
  directory = Path.home() / '.ssh/config.d'
  directory.mkdir(parents=True, exist_ok=True)
  entry = directory / ('ci-' + host)
  entry.write_text(f'Host {host}\n{hostname}  User bduff\n  IdentityFile ~/.ssh/home_id_ed25519\n  AddKeysToAgent yes\n  UseKeychain yes\n')
  entry.chmod(0o600)
  config = Path.home() / '.ssh/config'
  include = 'Include ~/.ssh/config.d/ci-*'
  lines = config.read_text().splitlines() if config.exists() else []
  config.write_text(include + '\n' + '\n'.join(line for line in lines if line.strip() != include) + '\n')
  config.chmod(0o600)
  print(entry.read_text())
  PY
  ssh -G <host> | grep -E '^(hostname|user|identityfile) '
  ```

- [ ] Install your public key {#b2 who=laptop hosts=mac,beelink-ser,nuc11}

  Requires B1 (macOS) or B6 (Linux): the managed `ci-<host>` entry that names the host, the account and the key. Answer `yes` to the host key question, then type the account password once.

  ```sh
  ssh-copy-id -i ~/.ssh/home_id_ed25519.pub <host>
  ```

- [ ] Add the Azure Spot VM to your SSH config and wait for cloud-init {#b7 who=laptop hosts=azure-spot}

  Requires A15 and A20. The VM joined Tailscale in A19 and has no other way in, so `BOOTSTRAP_ADDR='tailnet'` uses its Tailscale name. Verify `cloud-init` finished cleanly before editing packages or mounts.

  ```sh
  HOST='<host>' BOOTSTRAP_ADDR='tailnet' python3 - <<'PY'
  import os, re
  from pathlib import Path
  host, addr = os.environ['HOST'], os.environ['BOOTSTRAP_ADDR'].strip()
  assert re.fullmatch(r'[a-z]+', host) and '<' not in addr and addr
  hostname = '' if addr == 'tailnet' else f'  HostName {addr}\n'
  directory = Path.home() / '.ssh/config.d'
  directory.mkdir(parents=True, exist_ok=True)
  entry = directory / ('ci-' + host)
  entry.write_text(f'Host {host}\n{hostname}  User bduff\n  IdentityFile ~/.ssh/home_id_ed25519\n  AddKeysToAgent yes\n  UseKeychain yes\n')
  entry.chmod(0o600)
  config = Path.home() / '.ssh/config'
  include = 'Include ~/.ssh/config.d/ci-*'
  lines = config.read_text().splitlines() if config.exists() else []
  config.write_text(include + '\n' + '\n'.join(line for line in lines if line.strip() != include) + '\n')
  config.chmod(0o600)
  print(entry.read_text())
  PY
  ssh -G <host> | grep -E '^(hostname|user|identityfile) '
  ssh <host> 'cloud-init status --wait'
  ```

- [ ] Confirm passwordless login {#b3 who=laptop}

  Requires B1 (macOS) or B6 (Linux) and the key from B2. Expect the host name, the OS version and the account name, with no prompt.

  ```sh
  ssh -o BatchMode=yes <host> 'hostname; sw_vers -productVersion 2>/dev/null || lsb_release -ds; id -un'
  ```

- [ ] Allow sudo without a password, for the duration of setup {#b4 who=laptop}

  Requires B1 (macOS) or B6 (Linux) and B3. The account is the one in that managed entry (`brianduff` on macOS, `bduff` on Linux), and the command below reads it from the host with `id -un`, so there is nothing to edit. An interactive SSH session supplies the account password; the final check must return `SUDO_OK` before any `who=claude` step. L3 removes this temporary grant.

  ```sh
  ssh -t <host> 'LOGIN=$(id -un); printf "%s ALL=(ALL) NOPASSWD: ALL\n" "$LOGIN" | sudo tee /etc/sudoers.d/ci-bootstrap >/dev/null && sudo chmod 440 /etc/sudoers.d/ci-bootstrap && sudo visudo -cf /etc/sudoers.d/ci-bootstrap'
  ssh <host> 'sudo -n true && echo SUDO_OK'
  ```

- [ ] Fix the hostname and the SSH shell path (macOS) {#b5 who=claude hosts=mac}

  Sets all three macOS names so the hostname never flips to `.localdomain`, and puts Homebrew on the path of non-interactive SSH commands.

  ```sh
  sudo scutil --set ComputerName <host>
  sudo scutil --set LocalHostName <host>
  sudo scutil --set HostName <host>
  printf '%s\n' 'export PATH="/opt/homebrew/bin:/opt/homebrew/sbin:$PATH"' > ~/.zshenv
  hostname
  ```

## C. Power, login and background noise

### macOS

- [ ] Record what the machine is {#c1 who=claude hosts=mac}

  ```sh
  sw_vers; sysctl -n hw.model hw.ncpu hw.memsize; df -h / | tail -1; fdesetup status; diskutil list external physical
  ```

  Reference: M6 mini `Mac18,5`, 12 cores, 16 GB, 228 GB; M4 mini `Mac16,10`, 10 cores, 16 GB, 228 or 460 GB; Mac Studio `Mac17,14`, 18 cores, 64 GB, 994 GB.

- [ ] Bring macOS to 27.2.1 if it is older {#c2 who=laptop hosts=mac}

  Skip if C1 showed 27.2.1 or newer.

  ```sh
  ssh <host> 'softwareupdate --list'
  ssh -t <host> 'sudo softwareupdate --install "LABEL FROM THE LIST" --restart'
  ```

- [ ] Turn FileVault off if it is on {#c3 who=laptop hosts=mac}

  If FileVault is on, disable it in an interactive SSH session, then wait for decryption to finish before C4. Repeating the check when off makes no change.

  ```sh
  ssh -t <host> 'if ! fdesetup status | grep -q "FileVault is Off"; then sudo fdesetup disable; fi; fdesetup status'
  ```

  Do not advance until the output is `FileVault is Off.`

- [ ] Enable automatic login {#c4 who=screen-sharing hosts=mac}

  Every service on a Mac is a LaunchAgent in the GUI session (Buildkite agents, the worker, Beszel, exporters); nothing starts after a reboot until `brianduff` is logged in at the console. Run it in **Terminal on the Mac itself**: over SSH it fails with `SACSetAutoLoginPassword error:22`. The trailing `-password -` is what makes it ask.

  ```sh
  sudo sysadminctl -autologin set -userName brianduff -password -
  ```

  Confirm from the laptop (expect `Automatic login user: brianduff` and a root-owned `/etc/kcpassword`):

  ```sh
  ssh <host> 'sysadminctl -autologin status; sudo ls -l /etc/kcpassword'
  ```

- [ ] Never sleep, restart after power loss {#c5 who=claude hosts=mac}

  ```sh
  sudo pmset -a sleep 0 disksleep 0 displaysleep 10 standby 0 powernap 0 autorestart 1 womp 1 tcpkeepalive 1 ttyskeepawake 1 lowpowermode 0
  pmset -g | grep -E ' sleep|disksleep|standby|powernap|autorestart|womp'
  ```

- [ ] Turn Wi-Fi off {#c6 who=claude hosts=mac}

  With Wi-Fi on, `<host>.local` resolves to two addresses and worker traffic can leave the wire. The guard checks whichever wired port carries the default route.

  ```sh
  WIFI=$(networksetup -listallhardwareports | awk '/Wi-Fi/{getline; print $2}')
  DEF=$(route -n get default | awk '/interface:/{print $2}')
  [ "$DEF" != "$WIFI" ] && [ -n "$(ipconfig getifaddr $DEF)" ] && sudo networksetup -setairportpower "$WIFI" off
  networksetup -getairportpower "$WIFI"; echo "$DEF $(ipconfig getifaddr $DEF)"
  ```

- [ ] Stop macOS and the App Store updating by themselves {#c7 who=claude hosts=mac}

  Security data updates stay on.

  ```sh
  sudo defaults write /Library/Preferences/com.apple.SoftwareUpdate AutomaticallyInstallMacOSUpdates -bool false
  sudo defaults write /Library/Preferences/com.apple.SoftwareUpdate AutomaticDownload -bool false
  sudo defaults write /Library/Preferences/com.apple.commerce AutoUpdate -bool false
  ```

  ```sh
  defaults read /Library/Preferences/com.apple.SoftwareUpdate AutomaticallyInstallMacOSUpdates
  defaults read /Library/Preferences/com.apple.SoftwareUpdate AutomaticDownload
  defaults read /Library/Preferences/com.apple.commerce AutoUpdate
  ```

- [ ] Turn Spotlight indexing off {#c8 who=claude hosts=mac}

  ```sh
  sudo mdutil -a -i off
  mdutil -a -s
  ```

  F adds per-volume markers after storage setup.

- [ ] Quiet the rest {#c9 who=claude hosts=mac}

  ```sh
  sudo defaults write /Library/Preferences/com.apple.TimeMachine DoNotOfferNewDisksForBackup -bool true
  sudo defaults write "/Library/Application Support/CrashReporter/DiagnosticMessagesHistory.plist" AutoSubmit -bool false
  sudo systemsetup -settimezone America/Chicago
  ```

  ```sh
  defaults read /Library/Preferences/com.apple.TimeMachine DoNotOfferNewDisksForBackup
  defaults read '/Library/Application Support/CrashReporter/DiagnosticMessagesHistory.plist' AutoSubmit
  sudo systemsetup -gettimezone
  ```

- [ ] Solid-colour wallpaper, no screen saver {#c10 who=claude hosts=mac}

  The default video wallpaper runs `WallpaperAerialsExtension` and `VTDecoderXPCService` even headless; on the M6 minis the decoder leaked about 200 MB a minute until swap ran out (determinist panicked on 2026-11-18, rascal hung on 2026-11-19). Copy the solid-colour setting from a fleet Mac:

  ```sh
  # Laptop
  ssh -n anaplian 'cat ~/Library/Application\ Support/com.apple.wallpaper/Store/Index.plist' | ssh <host> 'D=~/Library/Application\ Support/com.apple.wallpaper/Store; cp -p "$D/Index.plist" ~/wallpaper-Index.plist.before-solid-colour; cat > "$D/Index.plist.new" && plutil -lint "$D/Index.plist.new" && mv "$D/Index.plist.new" "$D/Index.plist"'
  # On <host>
  defaults -currentHost write com.apple.screensaver idleTime -int 0
  killall -9 WallpaperAgent; sleep 4; killall WallpaperAerialsExtension VTDecoderXPCService 2>/dev/null
  sleep 10; pgrep -x VTDecoderXPCService || echo "no decoder running"
  ```

### Linux

- [ ] Verify the provisioned Azure Spot VM shape and `Deallocate` eviction policy (Azure Spot) {#c22 who=claude hosts=azure-spot}

  Fail closed before configuring anything if the VM is the wrong architecture, Ubuntu release, SKU, vCPU/RAM tier, or Spot eviction policy. `evictionPolicy` **must** be `Deallocate` (not `Delete`) so Spot preemption preserves the persistent OS disk while resetting only the local NVMe disks.

  ```sh
  python3 - <<'PY'
  import json, os, platform, re, subprocess, urllib.request
  from pathlib import Path
  arch = platform.machine()
  assert arch == 'x86_64', f'Expected x86_64, got {arch}'
  os_rel = dict(re.findall(r'^([A-Z_]+)="?([^"\n]+)"?$', Path('/etc/os-release').read_text(), re.M))
  assert os_rel.get('ID') == 'ubuntu' and os_rel.get('VERSION_ID') == '26.04', os_rel
  cpus = os.cpu_count() or 0
  assert cpus == 32, f'Expected 32 vCPUs on Standard_F32ads_v7, got {cpus}'
  mem_kb = int(re.search(r'^MemTotal:\s+(\d+)\s+kB$', Path('/proc/meminfo').read_text(), re.M).group(1))
  ram_gib = mem_kb / (1024 * 1024)
  assert ram_gib >= 120.0, f'Expected ~128 GiB RAM class (>=120 GiB MemTotal), got {ram_gib:.1f} GiB'
  if os.environ.get('IMDS_FIXTURE_JSON'):
      compute = json.loads(Path(os.environ['IMDS_FIXTURE_JSON']).read_text())
  else:
      opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
      req = urllib.request.Request(
          'http://169.254.169.254/metadata/instance/compute?api-version=2021-02-01',
          headers={'Metadata': 'true'},
      )
      with opener.open(req, timeout=5) as resp:
          compute = json.load(resp)
  vm_size = compute.get('vmSize')
  priority = compute.get('priority')
  eviction = compute.get('evictionPolicy')
  assert vm_size == 'Standard_F32ads_v7', f'Expected vmSize=Standard_F32ads_v7, got {vm_size!r}'
  assert priority == 'Spot', f'Expected priority=Spot, got {priority!r}'
  assert eviction == 'Deallocate', f'Expected evictionPolicy=Deallocate (persistent OS disk), got {eviction!r}'
  print(f'AZURE_SPOT_VM_OK size={vm_size} cpus={cpus} ram_gib={ram_gib:.1f} eviction={eviction}')
  PY
  lsblk -o NAME,SIZE,TYPE,TRAN,FSTYPE,LABEL,MOUNTPOINTS,MODEL
  ```

- [ ] Record the firmware version {#a7 who=claude hosts=beelink-ser,nuc11}

  After B4, record the firmware from the installed OS:

  ```sh
  cat /sys/class/dmi/id/product_name /sys/class/dmi/id/bios_version
  ```

  Boards of one model should ideally run one BIOS, but no update is required for this runbook: zoologist runs `PATGL357.0058` and diziet `PATGL357.0051` (its power setting is reachable on 0051, further down the same page). headcrash runs `GPT.4xx.SERM2.V105`, empiricist `HPT.2xx.SERMP.V035`.

- [ ] Record what the machine is {#c11 who=claude hosts=beelink-ser,nuc11}

  The board model gives the BIOS menu path for A8.

  ```sh
  . /etc/os-release; echo "$PRETTY_NAME"; uname -r; nproc; free -g | sed -n 2p
  cat /sys/class/dmi/id/sys_vendor /sys/class/dmi/id/product_name /sys/class/dmi/id/board_name /sys/class/dmi/id/bios_version
  lsblk -o NAME,SIZE,TYPE,TRAN,FSTYPE,LABEL,MOUNTPOINT,MODEL
  ip -br addr | grep -v '^lo'
  ```

  On an AMD Beelink, `free -g` reporting about 32 GB less than installed means A9 has not been done.

- [ ] Stop forwarded `LC_*` locale warnings {#c21 who=claude hosts=linux}

  A macOS client forwards `LC_CTYPE=UTF-8`, which is not a locale on the host, so every perl and apt command prints `Setting locale failed` noise from then on. Ubuntu's `sshd_config` accepts `LANG LC_*`; `AcceptEnv` lines accumulate, so a drop-in cannot remove one and the line in the main file is edited in place (a copy is kept once). Run it before C13. Repeating it makes no change.

  ```sh
  sudo cp --update=none /etc/ssh/sshd_config /etc/ssh/sshd_config.ci-orig
  sudo sed -i -E '/^[[:space:]]*AcceptEnv[[:space:]]/ s/[[:space:]]+LC_\*([[:space:]]|$)/\1/' /etc/ssh/sshd_config
  sudo grep -rn AcceptEnv /etc/ssh/sshd_config /etc/ssh/sshd_config.d/
  sudo sshd -t && sudo systemctl reload ssh
  sudo sshd -T | grep -i '^acceptenv'
  ```

  Expect `acceptenv` lines without any `LC_*` pattern (other variables such as `COLORTERM` and `NO_COLOR` may remain). Then from the laptop, over a fresh SSH connection, expect no warning:

  ```sh
  ssh <host> 'locale 2>&1 | head -n 3'
  ```

- [ ] Update and install the base packages {#c13 who=claude hosts=beelink-ser,nuc11}

  ```sh
  sudo apt-get update && sudo DEBIAN_FRONTEND=noninteractive apt-get -y full-upgrade
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y \
    build-essential git perl python3 unzip zip jq curl ca-certificates gnupg patch coreutils \
    pkg-config libssl-dev tmux bubblewrap netcat-openbsd \
    avahi-daemon libnss-mdns ufw htop smartmontools nvme-cli
  ```

  `bubblewrap` is required by the worker's action sandbox. `tmux` is on headcrash only today; install it everywhere so a test that needs it does not fail on one worker.

- [ ] Update and install worker base packages without mDNS or Buildkite agent (Azure Spot) {#c23 who=claude hosts=azure-spot}

  Install the same compiler (`build-essential`), bubblewrap sandbox, and host runtime/disk tools as the Linux worker fleet, omitting `avahi-daemon`/`libnss-mdns` (no `.local` LAN broadcast on an Azure VNet) and omitting `buildkite-agent`.

  ```sh
  sudo apt-get update && sudo DEBIAN_FRONTEND=noninteractive apt-get -y full-upgrade
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y \
    build-essential git perl python3 unzip zip jq curl ca-certificates gnupg patch coreutils \
    pkg-config libssl-dev tmux bubblewrap netcat-openbsd \
    ufw htop nvme-cli parted e2fsprogs util-linux lsof sysstat locales
  /usr/bin/gcc --version | head -n 1
  /usr/bin/bwrap --version
  ```

- [ ] Hostname, time zone and locale {#c14 who=claude hosts=beelink-ser,nuc11}

  The locale is inherited by the Buildkite agent and changes sort order in builds.

  ```sh
  sudo hostnamectl set-hostname <host>
  sudo timedatectl set-timezone America/Los_Angeles
  sudo locale-gen en_US.UTF-8 && sudo update-locale LANG=en_US.UTF-8
  ```

  ```sh
  hostnamectl --static; timedatectl show -p Timezone
  cat /etc/default/locale
  ```

- [ ] Pin unique `[a-z]+` hostname across cloud-init reallocations, time zone, and locale (Azure Spot) {#c24 who=claude hosts=azure-spot}

  Without `preserve_hostname: true`, Azure `cloud-init` resets the guest hostname back to the Azure VM resource name on reallocation, breaking `sandbox-status.py` (`socket.gethostname().split(".")[0]`) and worker identity checks.

  ```sh
  python3 -c 'import re; assert re.fullmatch(r"[a-z]+", "<host>"), "Spot hostname must match ^[a-z]+$"'
  sudo mkdir -p /etc/cloud/cloud.cfg.d
  printf 'preserve_hostname: true\n' | sudo tee /etc/cloud/cloud.cfg.d/90-ci-preserve-hostname.cfg >/dev/null
  sudo hostnamectl set-hostname <host>
  sudo timedatectl set-timezone America/Los_Angeles
  sudo locale-gen en_US.UTF-8 && sudo update-locale LANG=en_US.UTF-8
  hostnamectl --static
  cat /etc/cloud/cloud.cfg.d/90-ci-preserve-hostname.cfg
  timedatectl show -p Timezone
  cat /etc/default/locale
  ```

- [ ] Never sleep, suspend or hibernate {#c15 who=claude hosts=linux}

  ```sh
  sudo systemctl mask sleep.target suspend.target hibernate.target hybrid-sleep.target
  sudo mkdir -p /etc/systemd/logind.conf.d
  printf '[Login]\nHandleLidSwitch=ignore\nHandleLidSwitchExternalPower=ignore\nHandleSuspendKey=ignore\nHandleHibernateKey=ignore\nIdleAction=ignore\n' | sudo tee /etc/systemd/logind.conf.d/50-never-sleep.conf >/dev/null
  sudo systemctl kill -s HUP systemd-logind
  ```

  ```sh
  systemctl is-enabled sleep.target suspend.target hibernate.target hybrid-sleep.target
  cat /etc/systemd/logind.conf.d/50-never-sleep.conf
  ```

- [ ] Security updates without surprise restarts {#c16 who=claude hosts=linux}

  Unattended security updates stay on; the machine never reboots itself, and `needrestart` leaves the agent and the login user's services (the worker) alone.

  ```sh
  printf 'Unattended-Upgrade::Automatic-Reboot "false";\n' | sudo tee /etc/apt/apt.conf.d/52-ci-no-auto-reboot >/dev/null
  if [ -d /etc/needrestart ]; then sudo mkdir -p /etc/needrestart/conf.d
    printf '$nrconf{override_rc}{qr(^buildkite-agent)} = 0;\n$nrconf{override_rc}{qr(^user@)} = 0;\n' | sudo tee /etc/needrestart/conf.d/50-ci.conf >/dev/null; fi
  ```

  ```sh
  cat /etc/apt/apt.conf.d/52-ci-no-auto-reboot
  if [ -d /etc/needrestart ]; then cat /etc/needrestart/conf.d/50-ci.conf; fi
  ```

- [ ] Answer as `<host>.local` on IPv4 only {#c17 who=claude hosts=beelink-ser,nuc11}

  Keep Avahi on IPv4. This updates active or commented values in their correct sections and adds missing sections/keys; running it again produces the same configuration.

  ```sh
  sudo python3 - <<'PY'
  from pathlib import Path
  import re
  p = Path('/etc/avahi/avahi-daemon.conf')
  lines = p.read_text().splitlines()
  for section, key in [('server', 'use-ipv6'), ('publish', 'publish-aaaa-on-ipv4')]:
      header = '[' + section + ']'
      matches = [i for i, line in enumerate(lines) if line.strip() == header]
      assert len(matches) <= 1, 'Duplicate section: ' + section
      if not matches:
          lines.extend(['', header])
          matches = [len(lines) - 1]
      start = matches[0] + 1
      stop = next((i for i in range(start, len(lines)) if lines[i].lstrip().startswith('[')), len(lines))
      kept = [line for line in lines[start:stop] if not re.match(r'\s*[#;]?\s*' + key + r'\s*=', line)]
      lines[start:stop] = [key + '=no'] + kept
  p.write_text('\n'.join(lines) + '\n')
  PY
  sudo systemctl restart avahi-daemon
  grep -E '^(use-ipv6|publish-aaaa-on-ipv4)=' /etc/avahi/avahi-daemon.conf
  systemctl is-active avahi-daemon
  ```

- [ ] Firewall {#c18 who=claude hosts=beelink-ser,nuc11}

  Workers need no inbound ports beyond SSH, the tailnet and the sandbox status reporter (TCP 9787, from the LAN).

  ```sh
  sudo ufw allow OpenSSH
  sudo ufw allow in on tailscale0
  sudo ufw allow 5353/udp
  sudo ufw allow from 192.168.4.0/22 to any port 9787 proto tcp
  sudo ufw --force enable
  ```

  ```sh
  sudo ufw status verbose
  ```

- [ ] Lock firewall to private connectivity (`tailscale0`) (Azure Spot) {#c25 who=claude hosts=azure-spot}

  Spot workers do not use mDNS (`5353/udp`) or the office `192.168.4.0/22` subnet, and must never expose TCP 9787 (`sandbox-status`) or TCP 9100 (`node_exporter`) on the Azure VNet interface. Allow inbound traffic on `tailscale0`; if the current bootstrap SSH session has not yet moved to Tailscale, keep a temporary rule scoped strictly to the current SSH client IP so enabling `ufw` cannot drop the session, and remove that rule in L4.

  ```sh
  sudo ufw default deny incoming
  sudo ufw default allow outgoing
  sudo ufw allow in on tailscale0
  CLIENT_IP=$(printf '%s' "${SSH_CLIENT:-}" | awk '{print $1}')
  if [ -n "$CLIENT_IP" ] && ! python3 -c "import ipaddress,sys; sys.exit(0 if ipaddress.ip_address(sys.argv[1]) in ipaddress.ip_network('100.64.0.0/10') else 1)" "$CLIENT_IP"; then
    sudo ufw allow from "$CLIENT_IP" to any port 22 proto tcp comment 'ci-bootstrap-ssh'
  fi
  sudo ufw --force enable
  sudo ufw status verbose
  ```

- [ ] Swap {#c19 who=claude hosts=beelink-ser,nuc11}

  First lower `vm.swappiness` from the default 60 to 10 and persist it: the workers hold large tmpfs mounts and action peaks, and a high value pushes anonymous pages to swap while page cache and RAM headroom are still available. Repeating it rewrites the same file.

  ```sh
  printf 'vm.swappiness = 10\n' | sudo tee /etc/sysctl.d/90-ci-swappiness.conf
  sudo sysctl --system >/dev/null
  sysctl vm.swappiness
  ```

  Retain the installer's swap. If more is needed for action peaks, choose the additional GiB below (headcrash uses 24 GiB in `/swap2.img`). This creates only a missing file, preserves active swap, and adds one fstab entry. Check disk headroom first.

  ```sh
  df -h /; swapon --show
  EXTRA_GIB='<additional-GiB>'
  case "$EXTRA_GIB" in ''|*[!0-9]*) echo 'Set EXTRA_GIB first'; exit 1;; esac
  if [ ! -e /swap2.img ]; then
    sudo fallocate -l "${EXTRA_GIB}G" /swap2.img && sudo chmod 600 /swap2.img && sudo mkswap /swap2.img || exit 1
  fi
  sudo blkid /swap2.img | grep 'TYPE="swap"' || exit 1
  if ! swapon --show=NAME --noheadings | grep -qx /swap2.img; then sudo swapon /swap2.img; fi
  grep -qE '^/swap2\.img[[:space:]]' /etc/fstab || printf '/swap2.img none swap sw 0 0\n' | sudo tee -a /etc/fstab
  swapon --show
  grep '^/swap2.img ' /etc/fstab
  ```

- [ ] Tune swappiness and keep swap off the disposable SSD (Azure Spot) {#c26 who=claude hosts=azure-spot}

  `Standard_F32ads_v7` provides 128 GiB RAM for a 32-slot worker capped at `MemoryHigh=112G`/`MemoryMax=120G` (J23) with zero Buildkite agents, leaving at least ~5 GiB outside the worker for the OS; page cache and tmpfs used by actions count inside the cap. Lower `vm.swappiness` to 10, keep large swap files off the persistent OS disk, and never place swap on a disposable local disk (where preemption wipes the device).

  ```sh
  printf 'vm.swappiness = 10\n' | sudo tee /etc/sysctl.d/90-ci-swappiness.conf
  sudo sysctl --system >/dev/null
  if [ -f /etc/waagent.conf ]; then
    sudo sed -i -E 's/^ResourceDisk\.EnableSwap=.*/ResourceDisk.EnableSwap=n/' /etc/waagent.conf
    grep -E '^ResourceDisk\.(Format|EnableSwap)=' /etc/waagent.conf || true
  fi
  sysctl vm.swappiness
  swapon --show
  ```

## D. Packages and tools

### macOS

- [ ] Install Homebrew {#d1 who=claude hosts=mac}

  (also installs the Command Line Tools).

  ```sh
  NONINTERACTIVE=1 /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
  touch ~/.zprofile
  grep -qxF 'eval "$(/opt/homebrew/bin/brew shellenv zsh)"' ~/.zprofile || printf '%s\n' 'eval "$(/opt/homebrew/bin/brew shellenv zsh)"' >> ~/.zprofile
  grep 'brew shellenv' ~/.zprofile
  ```

  ```sh
  mkdir -p ~/Library/LaunchAgents
  ls -ld ~/Library/LaunchAgents
  ```

- [ ] Install the fleet packages {#d2 who=claude hosts=mac}

  Not `xcodes` (its formula fails on macOS 27). `bazelisk` provides `bazel`; each repo's `.bazelversion` picks the version (9.3.3 in mono).

  ```sh
  brew install aria2 bazelisk beszel-agent gh git gnupg htop jj node tailscale
  brew install buildkite/buildkite/buildkite-agent@3
  which bazel; buildkite-agent --version; jj --version; tailscale version | head -1
  ```

- [ ] Copy the git and jj identity from a fleet Mac {#d3 who=claude hosts=mac}

  ```sh
  ssh anaplian 'cat ~/.gitconfig' | ssh <host> 'cat > ~/.gitconfig'
  ssh anaplian 'cat ~/.config/jj/config.toml' | ssh <host> 'mkdir -p ~/.config/jj && cat > ~/.config/jj/config.toml'
  ```

- [ ] Show the hostname in the menu bar {#d4 who=claude hosts=mac}

  SwiftBar shows the hostname in a Screen Sharing window. Run on the new Mac after Homebrew; create its plugin and LaunchAgent without needing a source plist.

  ```sh
  brew list --cask swiftbar >/dev/null 2>&1 || brew install --cask swiftbar
  xattr -dr com.apple.quarantine /Applications/SwiftBar.app
  PLUGIN="$HOME/Library/Application Support/SwiftBar/Plugins"
  mkdir -p "$PLUGIN" ~/Library/LaunchAgents
  printf '#!/bin/sh\n/usr/sbin/scutil --get LocalHostName\n' > "$PLUGIN/hostname.1h.sh"
  chmod 755 "$PLUGIN/hostname.1h.sh"
  defaults write com.ameba.SwiftBar PluginDirectory -string "$PLUGIN"
  defaults write com.ameba.SwiftBar SUEnableAutomaticChecks -bool false
  python3 - <<'PY'
  import plistlib
  from pathlib import Path
  p = Path.home() / 'Library/LaunchAgents/local.swiftbar.plist'
  p.write_bytes(plistlib.dumps(dict(Label='local.swiftbar', ProgramArguments=['/usr/bin/open', '-a', '/Applications/SwiftBar.app'], RunAtLoad=True, LimitLoadToSessionType='Aqua')))
  PY
  plutil -lint ~/Library/LaunchAgents/local.swiftbar.plist
  launchctl print gui/$(id -u)/local.swiftbar >/dev/null 2>&1 || launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/local.swiftbar.plist
  defaults read com.ameba.SwiftBar PluginDirectory
  defaults read com.ameba.SwiftBar SUEnableAutomaticChecks
  "$PLUGIN/hostname.1h.sh"
  ```

- [ ] Check out the remote-execution files {#d5 who=claude hosts=mac}

  Later steps install exporters and probes from this sparse checkout. Keep it on the internal disk.

  ```sh
  [ -d ~/mono-re ] || { git clone --depth 1 --filter=blob:none --sparse https://github.com/spinyfin/mono.git ~/mono-re && git -C ~/mono-re sparse-checkout set tools/remote-execution; }
  git -C ~/mono-re pull -q; git -C ~/mono-re log -1 --format='%h %s'
  ```

### Linux

- [ ] Install buildkite-agent 3.127.1 and hold it {#i8 who=claude hosts=beelink-ser,nuc11}

  ```sh
  sudo systemctl mask buildkite-agent.service
  curl -fsSL https://keys.openpgp.org/vks/v1/by-fingerprint/32A37959C2FA5C3C99EFBC32A79206696452D198 | sudo gpg --batch --yes --dearmor -o /usr/share/keyrings/buildkite-agent-archive-keyring.gpg
  echo "deb [signed-by=/usr/share/keyrings/buildkite-agent-archive-keyring.gpg] https://apt.buildkite.com/buildkite-agent stable main" | sudo tee /etc/apt/sources.list.d/buildkite-agent.list
  sudo apt-get update && sudo apt-get install -y buildkite-agent=3.127.1-12577 && sudo apt-mark hold buildkite-agent
  ```

  The mask prevents package installation or a reboot from starting an unconfigured agent. I12 removes it after all prerequisites and gates are ready.

  ```sh
  id buildkite-agent
  systemctl is-enabled buildkite-agent.service   # expected: masked
  apt-mark showhold | grep -x buildkite-agent
  ```

- [ ] Allow unprivileged user namespaces {#d6 who=claude hosts=beelink-ser,nuc11}

  Ubuntu blocks them through AppArmor; without them Bazel's `linux-sandbox` is silently never registered on the agent, and the worker's bubblewrap sandbox cannot start. Check as the agent user and as `bduff`.

  ```sh
  echo 'kernel.apparmor_restrict_unprivileged_userns = 0' | sudo tee /etc/sysctl.d/60-bazel-linux-sandbox.conf
  sudo sysctl --system >/dev/null
  unshare -Urm true && echo BDUFF_SANDBOX_OK
  sudo -u buildkite-agent -H unshare -Urm true && echo AGENT_SANDBOX_OK
  ```

- [ ] Allow unprivileged user namespaces and verify bubblewrap as `bduff` (Azure Spot) {#d10 who=claude hosts=azure-spot}

  Persist the AppArmor user-namespace sysctl on the OS disk and verify **strictly as unprivileged `bduff`** (never under `sudo`, which has `CAP_SYS_ADMIN` and succeeds even when unprivileged namespaces are blocked). There is no `buildkite-agent` account on Azure Spot workers.

  ```sh
  [ "$(id -u)" -ne 0 ] && [ "$(id -un)" = bduff ] || { echo 'Run as unprivileged bduff, not root'; exit 1; }
  echo 'kernel.apparmor_restrict_unprivileged_userns = 0' | sudo tee /etc/sysctl.d/60-bazel-linux-sandbox.conf
  sudo sysctl --system >/dev/null
  sysctl kernel.apparmor_restrict_unprivileged_userns user.max_user_namespaces
  unshare -Urm true && /usr/bin/bwrap --ro-bind / / --unshare-net --unshare-pid --proc /proc --dev /dev --tmpfs /tmp /bin/true && echo BDUFF_BWRAP_OK
  ```

- [ ] Install bazelisk as `bazel`, and the tools release jobs call {#d7 who=claude hosts=beelink-ser,nuc11}

  Install Bazelisk 1.29.0, GitHub CLI, Node 26 and Azure CLI. Run as `bduff` with setup sudo. The apt sources are written out explicitly (no vendor install scripts): GitHub CLI `stable main`, NodeSource `node_26.x`, and the Azure CLI repository with suite `resolute` (Ubuntu 26.04). Keyrings and source files are overwritten, so a repeat run produces the same files.

  ```sh
  curl -fL https://github.com/bazelbuild/bazelisk/releases/download/v1.29.0/bazelisk-amd64.deb -o /tmp/bazelisk-amd64.deb
  sudo apt-get install -y /tmp/bazelisk-amd64.deb
  test -e /usr/bin/bazel || sudo ln -s bazelisk /usr/bin/bazel
  sudo install -d -m 755 /etc/apt/keyrings
  curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg | sudo tee /etc/apt/keyrings/githubcli-archive-keyring.gpg >/dev/null
  curl -fsSL https://deb.nodesource.com/gpgkey/nodesource-repo.gpg.key | sudo gpg --batch --yes --dearmor -o /etc/apt/keyrings/nodesource.gpg
  curl -fsSL https://packages.microsoft.com/keys/microsoft.asc | sudo gpg --batch --yes --dearmor -o /etc/apt/keyrings/microsoft.gpg
  sudo chmod 644 /etc/apt/keyrings/githubcli-archive-keyring.gpg /etc/apt/keyrings/nodesource.gpg /etc/apt/keyrings/microsoft.gpg
  printf 'deb [arch=amd64 signed-by=/etc/apt/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main\n' | sudo tee /etc/apt/sources.list.d/github-cli.list
  printf 'deb [arch=amd64 signed-by=/etc/apt/keyrings/nodesource.gpg] https://deb.nodesource.com/node_26.x nodistro main\n' | sudo tee /etc/apt/sources.list.d/nodesource.list
  printf 'deb [arch=amd64 signed-by=/etc/apt/keyrings/microsoft.gpg] https://packages.microsoft.com/repos/azure-cli/ resolute main\n' | sudo tee /etc/apt/sources.list.d/azure-cli.list
  sudo apt-get update && sudo apt-get install -y gh nodejs azure-cli
  ```

  Print the source files and the installed versions:

  ```sh
  cat /etc/apt/sources.list.d/github-cli.list /etc/apt/sources.list.d/nodesource.list /etc/apt/sources.list.d/azure-cli.list
  bazelisk --version; gh --version; node --version; az version
  ```

- [ ] Match the host tools the workers have {#d8 who=claude hosts=linux}

  Tests use the host tool paths resolved by the agent (`_RUNTIME_TOOLS` in `tools/test-sandbox/repositories.bzl`). Ensure both historical awk paths exist before any build creates a tool snapshot. Do not delete or bypass Bazel caches to mask a differing tool path; correct the tool installation and undeclared inputs if a stale snapshot is found.

  ```sh
  sudo apt-get install -y gawk mawk
  readlink -f /usr/bin/awk
  ls -l /usr/bin/gawk /usr/bin/mawk
  ```

  From the laptop, resolve every tool in `_RUNTIME_TOOLS` (read from your mono checkout, so the list never goes stale) on each reachable Linux peer and on the new host, then diff each peer against the new host. Any line the diff prints is a tool that resolves to a different path; fix the installation, not the cache.

  ```sh
  TOOLS=$(sed -n '/^_RUNTIME_TOOLS = \[/,/^\]/p' <absolute-mono-checkout>/tools/test-sandbox/repositories.bzl | grep -o '"[^"]*"' | tr -d '"')
  for peer in headcrash empiricist zoologist <host>; do
    printf '%s\n' "$TOOLS" | ssh "$peer" 'while read -r t; do for d in /usr/bin /bin; do if [ -e "$d/$t" ]; then printf "%s %s\n" "$t" "$(readlink -f "$d/$t")"; break; fi; done; done' > "/tmp/ci-tools-$peer.txt"
  done
  for peer in headcrash empiricist zoologist; do echo "== $peer vs <host>"; diff "/tmp/ci-tools-$peer.txt" /tmp/ci-tools-<host>.txt && echo SAME; done
  ```

  Add diziet to both `for peer` lists after O3 restores it; it is offline now, so it is not in the lists above.

- [ ] Prepare the Linux checkout and disk tools {#d9 who=claude hosts=beelink-ser,nuc11}

  As `bduff`, create the public main checkout used by I11, J12–J14 and K10. Later Linux commands use `~/mono-re` (`$HOME/mono-re`); refresh it before maintenance. Disk partitioning in F6 requires `parted` and `lvm2`; O11/O12 need `lsof` and `iostat` (`sysstat`). These are not guaranteed by the base package list.

  ```sh
  sudo apt-get install -y parted lvm2 lsof sysstat
  test -d ~/mono-re/.git || git clone --depth 1 --branch main https://github.com/spinyfin/mono.git ~/mono-re
  git -C ~/mono-re pull --ff-only
  git -C ~/mono-re log -1 --format='%h %s'
  command -v parted; command -v lvcreate
  ```

  Prepare the agent-owned main checkout used by J16 as well; do not depend on the agent being able to traverse bduff's home. GitHub is public over HTTPS, so this does not require H5–H8 yet.

  ```sh
  sudo -u buildkite-agent -H bash -c 'test -d ~/mono-gate/.git || git clone --depth 1 --branch main https://github.com/spinyfin/mono.git ~/mono-gate; git -C ~/mono-gate pull --ff-only; git -C ~/mono-gate log -1 --format="%h %s"'
  ```

- [ ] Prepare `~/mono-re` and `bazelisk` for remote verification gates (Azure Spot) {#d11 who=claude hosts=azure-spot}

  Keep a public HTTPS checkout of `main` at `/home/bduff/mono-re` on the persistent OS disk (no GitHub SSH keys, tokens, or `buildkite-agent` user). Install `bazelisk` 1.29.0 as `/usr/bin/bazel` so J25 and L8 can drive native `linux-x86_64` per-worker gate builds from `~/mono-re` (a macOS laptop client targets `darwin-arm64` and cannot submit `linux-x86_64` `//tools/test-sandbox/...` actions directly).

  ```sh
  curl -fL https://github.com/bazelbuild/bazelisk/releases/download/v1.29.0/bazelisk-amd64.deb -o /tmp/bazelisk-amd64.deb
  sudo apt-get install -y /tmp/bazelisk-amd64.deb && rm -f /tmp/bazelisk-amd64.deb
  test -e /usr/bin/bazel || sudo ln -s bazelisk /usr/bin/bazel
  test -d ~/mono-re/.git || git clone --depth 1 --branch main https://github.com/spinyfin/mono.git ~/mono-re
  git -C ~/mono-re pull --ff-only
  git -C ~/mono-re log -1 --format='%h %s'
  bazelisk --version
  ```

## E. Tailscale

### macOS

The fleet runs the Homebrew daemon, not the Mac app, so the tunnel is up before anyone logs in.

- [ ] Start `tailscaled` as a root daemon {#e1 who=claude hosts=mac}

  ```sh
  sudo /opt/homebrew/bin/brew services start tailscale
  for i in $(seq 1 20); do [ -S /var/run/tailscaled.socket ] && break; sleep 1; done
  ```

- [ ] Join the tailnet {#e2 who=browser hosts=mac}

  The command prints a login URL; open it on the laptop and approve the machine. Once the laptop is on the same tailnet, MagicDNS resolves the bare name `<host>`, so L4 can drop the `HostName` line from B1's entry.

  ```sh
  sudo /opt/homebrew/bin/tailscale up --hostname=<host> --accept-routes --operator=brianduff
  tailscale ip -4
  ```

### Linux

- [ ] Install `tailscaled` {#e5 who=claude hosts=linux}

  A14 already does this at the console when the laptop is remote, and A19 does it for an Azure Spot VM; this step then only confirms it. It needs the setup sudo rule from B4, which is why a remote laptop must use A14 first.

  ```sh
  command -v tailscale >/dev/null || { curl -fsSL https://tailscale.com/install.sh -o /tmp/tailscale-install.sh && sh /tmp/tailscale-install.sh; }
  tailscale version
  systemctl is-active tailscaled
  ```

- [ ] Join the tailnet {#e6 who=browser hosts=linux}

  Run on the host, then approve the printed URL in the laptop browser. Repeating with the same options retains the joined node (A14, or A19 on Azure Spot, may already have joined it). With the laptop on the same tailnet, MagicDNS resolves the bare name `<host>`, so L4 can drop the `HostName` line from the managed SSH entry.

  ```sh
  sudo tailscale up --hostname=<host> --operator=bduff
  tailscale ip -4
  tailscale status
  ```

### Both

- [ ] Disable key expiry for `<host>` {#e3 who=browser}

  A node key expires after 180 days and the machine drops off the tailnet. In [login.tailscale.com/admin/machines](https://login.tailscale.com/admin/machines), search `<host>`, **⋯** › **Disable key expiry**. Confirm:

  ```sh
  ssh <host> 'tailscale status --json' | python3 -c "import json,sys; print('key expiry:', json.load(sys.stdin)['Self'].get('KeyExpiry') or 'disabled')"
  ```

- [ ] Check that the hub answers over Tailscale and on the LAN {#e4 who=claude hosts=mac}

  CI on this host reaches the hub as `rbe.dubh.org` (DNS A record for headcrash's Tailscale address, 100.125.86.125); the worker reaches it as `rbe.local`, published by headcrash's `rbe-alias.service`. If `rbe.local` does not resolve, the host is not on the hub's LAN.

  ```sh
  dscacheutil -q host -a name rbe.dubh.org | grep ip_address
  curl -s --max-time 10 -o /dev/null -w 'tailnet %{http_code}\n' http://rbe.dubh.org:50051/status
  dscacheutil -q host -a name rbe.local | grep ip_address
  nc -z -G 5 rbe.local 50061 && echo WORKER_PORT_OK
  ```

- [ ] Check that the hub answers over Tailscale and on the LAN {#e7 who=claude hosts=beelink-ser,nuc11}

  CI on this host reaches the hub as `rbe.dubh.org` (DNS A record for headcrash's Tailscale address, 100.125.86.125); the worker reaches it as `rbe.local`, published by headcrash's `rbe-alias.service`. If `rbe.local` does not resolve, the host is not on the hub's LAN.

  ```sh
  getent ahostsv4 rbe.dubh.org | head -1
  curl -s --max-time 10 -o /dev/null -w 'tailnet %{http_code}\n' http://rbe.dubh.org:50051/status
  getent ahostsv4 rbe.local | head -1; nc -z -w 5 rbe.local 50061 && echo WORKER_PORT_OK
  ```

- [ ] Verify the private connectivity prerequisite to the NativeLink hub (Azure Spot) {#e8 who=claude hosts=azure-spot}

  Azure Spot VMs are off the office LAN, so `rbe.local` mDNS does not exist and NativeLink's unauthenticated hub ports (`50051`, `50061`) must never be exposed publicly. Reach `headcrash` only over the approved private link (by default `HUB_HOST='rbe.dubh.org'` over direct WireGuard `tailscale0`, or an approved RFC1918 private tunnel interface `PRIVATE_IFACE`). Fail closed if `HUB_HOST` is `.local`, loopback, or a public IP, if the kernel routes to it over the public NIC, or if `headcrash`'s loopback-only admin port (`:50071`) is reachable over the network. Persist the verified endpoint on the OS disk in `~/nativelink/hub-endpoint.env`. This step proves reachability only: E9 measures sustained upload, and the RTT budget (`<= 60 ms` direct WireGuard UDP, not DERP-relayed) comes from the Azure-to-hub connectivity readiness analysis (`mono#5371`).

  ```sh
  HUB_HOST='rbe.dubh.org' PRIVATE_IFACE='tailscale0' python3 - <<'PY'
  import ipaddress, json, os, socket, subprocess, urllib.request
  from pathlib import Path
  hub = os.environ['HUB_HOST'].strip()
  expected_iface = os.environ['PRIVATE_IFACE'].strip()
  assert hub and not hub.endswith('.local') and hub not in ('localhost', '127.0.0.1'), f'Refusing LAN-only or loopback hub host: {hub!r}'
  if os.environ.get('CONNECTIVITY_FIXTURE_JSON'):
      fx = json.loads(Path(os.environ['CONNECTIVITY_FIXTURE_JSON']).read_text())
      addrs, route_out, status_code, worker_port_ok = fx['addrs'], fx['route'], fx['status_code'], fx['worker_port_ok']
      admin_port_reachable = bool(fx.get('admin_port_reachable', False))
  else:
      infos = socket.getaddrinfo(hub, 50051, socket.AF_INET, socket.SOCK_STREAM)
      addrs = sorted({info[4][0] for info in infos})
      assert addrs, f'{hub!r} resolved no IPv4 addresses'
      route_out = subprocess.check_output(['ip', '-4', 'route', 'get', addrs[0]], text=True).strip()
      opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
      with opener.open(f'http://{hub}:50051/status', timeout=10) as resp:
          status_code = resp.status
      with socket.create_connection((hub, 50061), timeout=5):
          worker_port_ok = True
      try:
          with socket.create_connection((hub, 50071), timeout=3):
              admin_port_reachable = True
      except OSError:
          admin_port_reachable = False
  tailscale_net = ipaddress.ip_network('100.64.0.0/10')
  for raw in addrs:
      ip = ipaddress.ip_address(raw)
      assert not ip.is_loopback and (ip in tailscale_net or ip.is_private), f'Hub {hub!r} resolved to non-private IPv4 {raw}'
  tokens = route_out.split()
  dev = tokens[tokens.index('dev') + 1] if 'dev' in tokens else ''
  assert dev == expected_iface, f'Expected route to {addrs[0]} via {expected_iface!r}, got {dev!r} ({route_out})'
  assert status_code == 200, f'Hub /status returned HTTP {status_code}'
  assert worker_port_ok, 'Worker scheduler port 50061 unreachable'
  assert not admin_port_reachable, 'Hub admin port 50071 must stay loopback-only on headcrash and never answer over the network'
  out_dir = Path(os.environ.get('NL_CONFIG_DIR', str(Path.home() / 'nativelink')))
  out_dir.mkdir(parents=True, exist_ok=True)
  (out_dir / 'hub-endpoint.env').write_text(f'NL_SPOT_HUB_HOST={hub}\nNL_SPOT_PRIVATE_IFACE={expected_iface}\n')
  print(f'PRIVATE_HUB_OK host={hub} ip={addrs[0]} dev={dev} status={status_code}')
  PY
  tailscale status | grep -i headcrash || true
  ping -c 5 -W 2 rbe.dubh.org || true
  ```

- [ ] Gate: sustain the cold-burst upload from the hub to the Spot worker (Azure Spot) {#e9 who=laptop hosts=azure-spot}

  Test inputs travel from `headcrash` to Azure, so the home **upload** direction is the constraint. Run this before the worker takes any work. The pass mark is the `mono#5371` cold-burst estimate: `21.68 GiB` in 20 minutes, `155.19 Mbps`. Send for the same 20 minutes, over `tailscale0`, on a direct WireGuard path both before and after (a DERP relay fails the gate).

  The run sends up to about 30 GB (capped at 200 Mbps) and can fill the home uplink: run it while CI is quiet, and tell anyone on the home network. `headcrash` needs `iperf3` (`ssh -t headcrash 'sudo apt-get install -y iperf3'`). Passing shows that the path has the raw capacity. It does not show that 155 Mbps is within the 70% upload budget (that needs about 222 Mbps raw), nor how one NativeLink stream performs; keep watching both during L10.

  ```sh
  set -euo pipefail
  OUT=$(mktemp -d)
  ssh <host> 'command -v iperf3 >/dev/null || sudo DEBIAN_FRONTEND=noninteractive apt-get install -y iperf3'
  ssh headcrash 'command -v iperf3 >/dev/null' || { echo 'Install iperf3 on headcrash first'; exit 1; }
  VM_IP=$(ssh <host> 'tailscale ip -4' | head -1)
  ssh headcrash "tailscale ping --until-direct --c 20 $VM_IP"
  ssh headcrash 'tailscale status --json' > "$OUT/before.json"
  # One-shot server, reachable only on the Tailscale address.
  ssh <host> "iperf3 --server --one-off --daemon --bind $VM_IP"
  ssh headcrash "iperf3 --client $VM_IP --parallel 8 --bitrate 25M --time 1200 --json" > "$OUT/iperf.json"
  ssh headcrash 'tailscale status --json' > "$OUT/after.json"
  VM_IP="$VM_IP" OUT="$OUT" python3 - <<'PY'
  import json, os
  from pathlib import Path
  REQUIRED_MBPS = 155.19  # mono#5371: cold 20-minute burst, headcrash to Azure
  out, vm_ip = Path(os.environ['OUT']), os.environ['VM_IP']
  run = json.loads((out / 'iperf.json').read_text())
  assert not run.get('error'), f"iperf3 failed: {run['error']}"
  assert run['start']['test_start']['reverse'] == 0, 'Wrong direction: headcrash must send'
  assert {c['remote_host'] for c in run['start']['connected']} == {vm_ip}, 'Test did not use the Tailscale address'
  for when in ('before', 'after'):
      peers = json.loads((out / f'{when}.json').read_text())['Peer'].values()
      match = [p for p in peers if vm_ip in (p.get('TailscaleIPs') or [])]
      assert len(match) == 1 and match[0].get('CurAddr'), f'No direct WireGuard path {when} the test (DERP relay?)'
  got = run['end']['sum_received']
  mbps = got['bits_per_second'] / 1e6
  assert got['seconds'] >= 1190, f"Not sustained: received for only {got['seconds']:.0f} s"
  assert mbps >= REQUIRED_MBPS, f'UPLOAD_TOO_SLOW {mbps:.1f} Mbps < {REQUIRED_MBPS} Mbps'
  record = {'peer': vm_ip, 'received_mbps': round(mbps, 2), 'required_mbps': REQUIRED_MBPS, 'seconds': got['seconds']}
  (out / 'upload-gate.json').write_text(json.dumps(record, indent=2) + '\n')
  slowest = min((i['sum']['bits_per_second'] / 1e6 for i in run['intervals']), default=0)
  print(f'SUSTAINED_UPLOAD_OK {mbps:.1f} Mbps (slowest interval {slowest:.1f} Mbps)')
  PY
  scp "$OUT/upload-gate.json" <host>:nativelink/upload-gate.json
  ```

  J24 refuses to start the worker without this record. If the gate fails, stop here and leave the worker disabled. Repeat it after any change to the home connection, the Azure region or the tailnet path.

- [ ] Pause the VM between tests, and start it again (Azure Spot) {#e10 who=laptop hosts=azure-spot}

  After E8 and E9, deallocate the VM if the hub release listed in A15 is not deployed yet. Tick this step when the VM is running again and you are ready to go on; if there is nothing to wait for, skip both blocks and tick it. The same two blocks pause and resume the VM at any later time. If its worker is already taking tests, drain it first (L7 with `RESUME=0`). L8 is the one place that deallocates without draining, on purpose.

  **While deallocated:**

  - VM compute is not charged.
  - The 128 GiB OS disk and the static public IP **still cost money** (about USD 13/month at the 2026-12-23 list prices), and the VM still counts against the Spot vCPU quota. Only N10 ends all charges.
  - Everything on the OS disk survives, including the Tailscale login and `upload-gate.json`. The **local temporary disks are lost** and come back empty and unformatted.

  Shutting down from inside the VM is not enough: a VM that is stopped but not deallocated is still charged.

  ```sh
  HOST='<host>' python3 - <<'PY'
  import os, subprocess, sys
  host = os.environ['HOST']
  vm = ['--resource-group', f'ci-spot-{host}', '--name', host, '--subscription', 'Boss', '--only-show-errors']
  subprocess.run(['az', 'vm', 'deallocate', *vm], check=True)
  state = subprocess.check_output(['az', 'vm', 'show', '--show-details', *vm, '--query', 'powerState', '-o', 'tsv'], text=True).strip()
  if state != 'VM deallocated':
      sys.exit(f'STOP: {host} is {state!r}, so it may still be charged')
  print('VM_DEALLOCATED_OK', host)
  PY
  ```

  To resume, start it. This restarts compute charges. Azure can refuse when it has no Spot capacity; try again later.

  ```sh
  HOST='<host>' python3 - <<'PY'
  import os, subprocess, sys, time
  host = os.environ['HOST']
  vm = ['--resource-group', f'ci-spot-{host}', '--name', host, '--subscription', 'Boss', '--only-show-errors']
  subprocess.run(['az', 'vm', 'start', *vm], check=True)
  state = subprocess.check_output(['az', 'vm', 'show', '--show-details', *vm, '--query', 'powerState', '-o', 'tsv'], text=True).strip()
  if state != 'VM running':
      sys.exit(f'STOP: {host} is {state!r}')
  for attempt in range(20):
      if subprocess.run(['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', f'bduff@{host}', 'true']).returncode == 0:
          print('VM_STARTED_OK', host)
          break
      time.sleep(10)
  else:
      sys.exit(f'STOP: {host} is running but does not answer over Tailscale')
  PY
  ```

## F. Storage

### macOS

CI hard-codes `/Volumes/ssd/bazel/{disk_cache,repo_cache}` and `/private/var/tmp/bazel_darwin_ci_output_base`. Disk headroom targets are in `disk-budget.md`: free space of max(40 GB, 15%) on the internal Data volume (75 GB on the large Macs), plus 4 GB temp and 2 GB per worker slot. CI's disk-cache GC cap is 11G on a small container and 46G on a large one (`.buildkite/steps/disk-cache-gc-cap.sh`).

| Mac type                                                 | `/Volumes/ssd`                                      | CI output bases                                                        | Step   |
| -------------------------------------------------------- | --------------------------------------------------- | ---------------------------------------------------------------------- | ------ |
| Internal disk ≥ 450 GB (Mac Studio)                      | APFS volume in the internal container, 100 GB quota | internal (`/private/var/tmp/...`)                                      | F1     |
| Internal disk < 450 GB, no external SSD (M6 minis)       | APFS volume in the internal container, 40 GB quota  | external disk `/Volumes/build-storage/ci-output-bases`, symlinked      | F1, F4 |
| External SSD for the caches (anaplian, skaffen, zakalwe) | the external SSD, named `ssd`                       | internal, or on the SSD where the internal disk is too small (zakalwe) | F3, F4 |

- [ ] An external SSD must mount with no user logged in, and must not be in `/etc/fstab` {#f3 who=laptop hosts=m6-mini,m4-mini}

  (needs your password). An external volume that mounts at login belongs to the login session; on skaffen a `configd` restart briefly left no logged-in user and macOS unmounted `/Volumes/ssd`, and every job then failed with `/Volumes/ssd (Permission denied)`. A volume listed in `/etc/fstab` does not get its mount point recreated after a restart (skaffen and zakalwe came back without the SSD on 2026-11-22).

  ```sh
  sudo defaults write /Library/Preferences/SystemConfiguration/autodiskmount AutomountDisksWithoutUserLogin -bool true
  sudo touch /etc/fstab
  sudo sed -i '' -e '\|/Volumes/ssd|d' -e '\|/Volumes/build-storage|d' /etc/fstab
  defaults read /Library/Preferences/SystemConfiguration/autodiskmount AutomountDisksWithoutUserLogin
  cat /etc/fstab
  ```

  Applies to every external disk: `/Volumes/ssd` and `/Volumes/build-storage`. After any restart check the mounts before trusting the host:

  ```sh
  mount | grep /Volumes/
  ```

- [ ] Create the internal volume named `ssd` {#f1 who=claude hosts=mac-studio,m6-mini}

  CI sizes its disk cache to a share of whatever volume it finds, and `df` reports the quota as the volume size.

  ```sh
  DISK=$(diskutil info -plist / | plutil -extract ParentWholeDisk raw -)
  GB=$(( $(diskutil info -plist / | plutil -extract APFSContainerSize raw -) / 1000000000 ))
  Q=40; [ "$GB" -ge 450 ] && Q=100
  mount | grep -q ' on /Volumes/ssd (' || sudo diskutil apfs addVolume $DISK APFS ssd -quota "$Q"g
  sudo chown brianduff:staff /Volumes/ssd
  sudo mdutil -i off /Volumes/ssd
  ```

  Expect a 37Gi volume (`Capacity Quota: 40000000000 B`) on a 228 GB mini, 93Gi on a larger disk.

  ```sh
  diskutil info /Volumes/ssd | grep -E 'Volume Name|Capacity Quota|File System Personality'
  ```

- [ ] Prepare the external `ssd` cache volume {#f9 who=laptop hosts=m4-mini}

  On the Mac over `ssh -t`, inspect `diskutil list external physical` and select the dedicated cache disk. **Erasing a disk destroys its contents:** only use an empty/new disk verified by identifier and capacity. An existing correctly mounted `ssd` is retained. Never create an internal `ssd` volume on these hosts (F1 is for Studios and M6 minis).

  ```sh
  diskutil list external physical
  diskutil info /Volumes/ssd
  ```

  If the dedicated disk has no filesystem yet, replace `/dev/diskN` below with that verified disk. The mount check makes a second run retain the volume.

  ```sh
  if ! mount | grep -q ' on /Volumes/ssd ('; then
    diskutil eraseDisk APFS ssd GPT /dev/diskN || exit 1
  fi
  sudo chown brianduff:staff /Volumes/ssd
  sudo mdutil -i off /Volumes/ssd
  diskutil info /Volumes/ssd | grep -E 'Device Identifier|Volume Name|File System Personality|Disk Size'
  ```

- [ ] Format the external build disk and move the CI output bases onto it {#f4 who=laptop hosts=m6-mini,zakalwe}

  Needed on any Mac whose internal disk cannot carry the output bases within the headroom target (the three M6 minis did this in December 2026; zakalwe uses `/Volumes/ssd/bazel/ci-output-bases`). The disk must be **case-insensitive APFS**: a case-sensitive output base breaks `mac-app-build` xctest bundle loading.

  ```sh
  BUILD_VOLUME=/Volumes/build-storage
  [ "$(scutil --get LocalHostName)" != zakalwe ] || BUILD_VOLUME=/Volumes/ssd
  diskutil list external physical          # find the disk identifier
  # M6 only, verified empty disk; retain an existing mounted build-storage volume.
  if [ "$BUILD_VOLUME" = /Volumes/build-storage ] && ! mount | grep -q ' on /Volumes/build-storage ('; then
    diskutil eraseDisk APFS build-storage GPT /dev/diskN || exit 1
  fi
  diskutil info "$BUILD_VOLUME" | grep Personality   # must read plain APFS
  sudo mdutil -i off "$BUILD_VOLUME"
  ```

  On a new host with no output bases yet, create the target and the symlink directly:

  ```sh
  BUILD_VOLUME=/Volumes/build-storage
  [ "$(scutil --get LocalHostName)" != zakalwe ] || BUILD_VOLUME=/Volumes/ssd
  mount | grep -q " on $BUILD_VOLUME (" || { echo "Expected build volume is not mounted"; exit 1; }
  sudo mkdir -p "$BUILD_VOLUME/ci-output-bases" && sudo chown brianduff:staff "$BUILD_VOLUME/ci-output-bases"
  if [ ! -L /private/var/tmp/bazel_darwin_ci_output_base ]; then
    if [ -d /private/var/tmp/bazel_darwin_ci_output_base ]; then
      rmdir /private/var/tmp/bazel_darwin_ci_output_base || exit 1
    fi
    ln -s "$BUILD_VOLUME/ci-output-bases" /private/var/tmp/bazel_darwin_ci_output_base
  fi
  chown -h brianduff:staff /private/var/tmp/bazel_darwin_ci_output_base
  stat -f '%u %Su' /private/var/tmp/bazel_darwin_ci_output_base   # must be 501 brianduff
  touch "$BUILD_VOLUME/.metadata_never_index"
  ```

  The symlink itself must be owned by `brianduff`. One made with `sudo ln -s` is owned by root, and every Bazel job then fails with `error: 13 Permission denied` (2026-12-08); repair it with:

  ```sh
  sudo chown -h brianduff:staff /private/var/tmp/bazel_darwin_ci_output_base
  ```

  On a host that already has output bases, follow the copy-and-verify migration in `disk-budget.md`, "Close the shortfalls", with every Bazel server stopped. Compare with `rsync -rlptDnciO --delete` (itemized, no owner/group), as that document does; a plain `diff -qr` follows dangling Bazel convenience symlinks and exits 2 (`diff -qr --no-dereference` was used by hand on the first hosts). Output bases contain read-only files: `chmod -R u+w` the old copy before deleting it. Before resuming agents, run the local `//tools/boss/app-macos/...` test gate from that document. A disconnected disk must stop builds; do not recreate the mount point on the internal disk.

  F2 runs after this step: its `.metadata_never_index` file would otherwise make `rmdir` fail. The commands select the existing F9 `/Volumes/ssd` on zakalwe and never erase or rename that cache disk.

  ```sh
  readlink /private/var/tmp/bazel_darwin_ci_output_base
  df -h /private/var/tmp/bazel_darwin_ci_output_base
  ```

  The link must point to the target selected above; an already-existing link to a different disk is not success.

- [ ] Create the cache directories and index markers {#f2 who=claude hosts=mac}

  ```sh
  mkdir -p /Volumes/ssd/bazel/disk_cache /Volumes/ssd/bazel/repo_cache
  mkdir -p ~/Library/Caches/bazel /private/var/tmp/bazel_darwin_ci_output_base
  touch /Volumes/ssd/.metadata_never_index ~/Library/Caches/bazel/.metadata_never_index /private/var/tmp/bazel_darwin_ci_output_base/.metadata_never_index
  ```

- [ ] Watch for privacy prompts on the external disk {#f5 who=screen-sharing hosts=mac}

  A removable-volume privacy prompt that nobody answers blocks filesystem calls in the kernel while SSH still answers. On the three Macs with `/Volumes/build-storage`, prompts naming `nativelink` appeared after the output bases moved (2026-12-09), and are suspected in git-fetch stalls there; zakalwe's `/Volumes/ssd` has not prompted. Keep Screen Sharing open through the first jobs and answer **Allow** for the process named. How to pre-grant this durably is still open (see J5 and I7).

### Linux

- [ ] `/mnt/ssd` for the agent's Bazel directories {#f6 who=claude hosts=beelink-ser,nuc11}

  I8 has created `buildkite-agent`. Choose a second internal SSD or an LVM volume on the boot disk. Use ext4 with no root reservation and `nofail`; do not put worker writes on USB. Inspect the device and capacity first. Formatting is only for a verified empty partition/LV; an existing filesystem must be retained.

  ```sh
  lsblk -o NAME,SIZE,TYPE,TRAN,FSTYPE,LABEL,MOUNTPOINT,MODEL
  sudo pvs; sudo vgs; sudo lvs
  ```

  For a new empty second disk, replace the persistent by-id path. A repeat run detects the existing partition and does not repartition it:

  ```sh
  DISK='/dev/disk/by-id/<verified-empty-internal-disk>'
  sudo wipefs -n "$DISK"; sudo smartctl -H "$DISK"
  if [ ! -b "$DISK-part1" ]; then
    test -z "$(sudo wipefs -n --noheadings -o TYPE "$DISK")" || { echo 'Disk has signatures; inspect it'; exit 1; }
    sudo parted -s "$DISK" mklabel gpt mkpart ssd ext4 1MiB 100%
    sudo udevadm settle
  fi
  ```

  Alternatively, with enough free space in the boot disk's volume group, create the LV once (choose its GiB size before running):

  ```sh
  sudo lvs /dev/ubuntu-vg/ssd >/dev/null 2>&1 || sudo lvcreate -y -L <GiB>G -n ssd ubuntu-vg
  sudo lvs /dev/ubuntu-vg/ssd
  ```

  For either choice, set `PART` to the verified partition or LV. This refuses to reformat an existing non-ext4 filesystem and replaces this mount's fstab entry instead of appending duplicates:

  ```sh
  PART='<absolute-partition-or-LV-path>'
  TYPE=$(sudo blkid -s TYPE -o value "$PART")
  if [ -z "$TYPE" ]; then
    test -z "$(sudo wipefs -n --noheadings -o TYPE "$PART")" || exit 1
    sudo mkfs.ext4 -L ssd -m 0 "$PART" || exit 1
  elif [ "$TYPE" != ext4 ]; then
    echo 'Existing non-ext4 filesystem: inspect before proceeding'; exit 1
  fi
  UUID=$(sudo blkid -s UUID -o value "$PART")
  sudo mkdir -p /mnt/ssd
  UUID="$UUID" sudo --preserve-env=UUID python3 - <<'PY'
  import os
  from pathlib import Path
  uuid = os.environ['UUID']
  assert uuid
  p = Path('/etc/fstab')
  lines = [line for line in p.read_text().splitlines() if line.lstrip().startswith('#') or len(line.split()) < 2 or line.split()[1] != '/mnt/ssd']
  p.write_text('\n'.join(lines + [f'UUID={uuid} /mnt/ssd ext4 defaults,nofail 0 2']) + '\n')
  PY
  sudo systemctl daemon-reload
  mountpoint -q /mnt/ssd || sudo mount /mnt/ssd
  test "$(findmnt -n -o UUID /mnt/ssd)" = "$UUID" || { echo 'Wrong mounted filesystem'; exit 1; }
  sudo install -d -o buildkite-agent -g buildkite-agent /mnt/ssd/bazel
  findmnt /mnt/ssd
  ls -ld /mnt/ssd/bazel
  ```

- [ ] A directory for the worker's store {#f7 who=claude hosts=beelink-ser,nuc11}

  The worker runs as `bduff`. Choose a disk with room for roughly twice the content cap (executable copies are not counted). Use the F6 SSD path below, or replace it with `/home/bduff/nativelink/worker-v1.8` for an adequately sized boot disk. Record this same absolute path in J13.

  ```sh
  DATA='/mnt/ssd/nativelink-linux-worker/v1.8'
  mountpoint -q /mnt/ssd || exit 1
  sudo install -d -o bduff -g bduff "$DATA"
  sudo -u bduff test -w "$DATA" && echo WORKER_STORE_WRITABLE
  ls -ld "$DATA"
  df -h "$DATA"
  ```

  For a boot-disk path, omit the `/mnt/ssd` mount check; do not create an SSD mount-point directory on the boot filesystem when the expected disk is absent.

- [ ] Move the Buildkite agent's cache off `/` {#f8 who=claude hosts=beelink-ser,nuc11}

  On a small root filesystem, put the agent cache on F6's mounted SSD before the agent starts. I8 has created its home and kept the service masked. This preserves an existing cache; a repeat run verifies the symlink. Do not run while any agent/Bazel process uses the cache.

  ```sh
  mountpoint -q /mnt/ssd || exit 1
  sudo python3 - <<'PY'
  from pathlib import Path
  import os, pwd, shutil
  user = pwd.getpwnam('buildkite-agent')
  source = Path(user.pw_dir) / '.cache'
  target = Path('/mnt/ssd/buildkite-agent-home/cache')
  if source.is_symlink():
      assert source.resolve() == target, 'unexpected cache symlink'
  else:
      assert not target.exists(), 'existing target: inspect before migrating'
      target.parent.mkdir(parents=True, exist_ok=True)
      if source.exists():
          shutil.copytree(source, target, symlinks=True)
          source.rename(source.with_name('.cache.before-ssd'))
      else:
          target.mkdir()
      shutil.chown(target.parent, user=user.pw_uid, group=user.pw_gid)
      for path in [target, *target.rglob('*')]:
          os.chown(path, user.pw_uid, user.pw_gid, follow_symlinks=False)
      source.symlink_to(target)
  print(source, '->', source.resolve())
  PY
  sudo -u buildkite-agent test -w /mnt/ssd/buildkite-agent-home/cache && echo CACHE_WRITABLE
  ```

  Keep `.cache.before-ssd` until the smoke build succeeds; its presence is intentional recovery space, not an active cache.

- [ ] Neutralize cloud-init / walinuxagent ephemeral mounts and lock `/mnt/ephemeral` (Azure Spot) {#f10 who=claude hosts=azure-spot}

  Never put a local NVMe temp disk in `/etc/fstab` by `UUID=` or `/dev/nvmeXn1`: Spot deallocation/reallocation replaces the physical temp disks with fresh devices (wiping any prior UUID), and NVMe controller indices can swap across boots. First disable `cloud-init`'s default `ephemeral0 -> /mnt` rule and `walinuxagent`'s `ResourceDisk.Format`, remove any `comment=cloudconfig` `/mnt` line from `/etc/fstab`, and unmount `/mnt` if it currently holds the Azure temp disk (refusing if `/mnt` holds anything else). Keep the underlying unmounted `/mnt/ephemeral` directory on `/` owned by `root:root` mode `0555` and empty so `bduff` can never write to `/` when unmounted.

  ```sh
  sudo mkdir -p /etc/cloud/cloud.cfg.d
  printf 'mounts:\n  - [ ephemeral0, null ]\n' | sudo tee /etc/cloud/cloud.cfg.d/90-nativelink-ephemeral.cfg >/dev/null
  if [ -f /etc/waagent.conf ]; then
    sudo sed -i -E 's/^ResourceDisk\.Format=.*/ResourceDisk.Format=n/; s/^ResourceDisk\.EnableSwap=.*/ResourceDisk.EnableSwap=n/' /etc/waagent.conf
  fi
  sudo python3 - <<'PY'
  import os, subprocess
  from pathlib import Path
  fstab = Path('/etc/fstab')
  lines = [
      line for line in fstab.read_text().splitlines()
      if line.lstrip().startswith('#')
      or len(line.split()) < 2
      or not (line.split()[1] == '/mnt' and 'cloudconfig' in line)
      and line.split()[1] != '/mnt/ephemeral'
  ]
  fstab.write_text('\n'.join(lines) + '\n')
  if subprocess.run(['mountpoint', '-q', '/mnt'], check=False).returncode == 0:
      src = subprocess.check_output(['findmnt', '-n', '-o', 'SOURCE', '/mnt'], text=True).strip()
      allowed = set()
      for link in ('/dev/disk/azure/resource', '/dev/disk/azure/resource-part1', '/dev/disk/cloud/azure_resource', '/dev/disk/cloud/azure_resource-part1'):
          if os.path.exists(link):
              allowed.add(os.path.realpath(link))
      real_src = os.path.realpath(src)
      model_ok = False
      pk = subprocess.check_output(['lsblk', '-no', 'PKNAME', real_src], text=True).strip().splitlines()
      whole = '/dev/' + pk[0].strip() if pk and pk[0].strip() else real_src
      model = subprocess.check_output(['lsblk', '-dn', '-o', 'MODEL', whole], text=True).strip()
      if model in ('Microsoft NVMe Direct Disk', 'Microsoft NVMe Direct Disk v2'):
          model_ok = True
      assert real_src in allowed or model_ok, f'Refusing to unmount unexpected /mnt source {src} (model={model!r})'
      subprocess.run(['umount', '/mnt'], check=True)
  mp = Path('/mnt/ephemeral')
  if subprocess.run(['mountpoint', '-q', str(mp)], check=False).returncode != 0:
      mp.mkdir(parents=True, exist_ok=True)
      assert not any(mp.iterdir()), '/mnt/ephemeral on root disk must be empty while unmounted'
      os.chown(mp, 0, 0)
      os.chmod(mp, 0o555)
  PY
  sudo systemctl daemon-reload
  ls -ld /mnt/ephemeral
  ```

- [ ] Install fail-closed boot/reallocation initializer for a disposable local SSD (Azure Spot) {#f11 who=claude hosts=azure-spot}

  Install `/etc/nativelink-ephemeral.conf`, `/usr/local/sbin/nativelink-ephemeral-init`, and `nativelink-ephemeral.service` on the persistent OS disk so every boot and post-eviction reallocation deterministically identifies and prepares one disposable local NVMe disk before `bduff`'s user units start:

  - **Positive identification + protected-disk exclusion:** matches only the whole disk resolved from `/dev/disk/azure/resource` or `/dev/disk/cloud/azure_resource`, or an NVMe disk whose `MODEL` is `Microsoft NVMe Direct Disk` / `Microsoft NVMe Direct Disk v2`; excludes any disk or parent backing `/`, `/boot`, `/boot/efi`, `/home`, `/var`, `/usr`, `/etc`, swap, or LVM/RAID/crypt holders; uses **one** matching disk of at least `550 GiB` (`590,558,003,200` B).
  - **One of the four disks, chosen by what it is.** `Standard_F32ads_v7` has four 880 GiB local disks. The initializer uses one and leaves the other three untouched: one is larger than the single 600 GiB disk of `Standard_D16ads_v5`, and even a quarter of Microsoft's published local read figures for this size (400,000 IOPS, 2,240 MB/s) is above that disk (75,000 IOPS, 1,000 MB/s), so striping would add a failure mode for no need. `/dev/nvmeXnY` names are never relied on, and the OS disk is NVMe too: the initializer keeps a disk already mounted or labelled `nl_ephemeral`, otherwise takes the first usable blank one, never takes the OS disk or a disk with a mounted or unexpected file system, and fails if no disk qualifies.
  - **Safe format vs retain:** retains and `fsck`s an existing `ext4` filesystem labelled `nl_ephemeral` across warm in-place reboots; formats fresh post-reallocation blank disks or Azure `"Temporary Storage"` disks with `mkfs.ext4 -F -m 0 -O large_dir -L nl_ephemeral` (`large_dir` prevents ext4 two-level htree `ENOSPC` at millions of small CAS blobs); **refuses fail-closed** if any other filesystem, label, or mountpoint is present.
  - **880 GiB disk / provisional 450 GiB CAS budget vs non-reflink `ext4` (`mono#5371`):** `ext4 -m 0` on 880 GiB yields ~860 GiB usable. In NativeLink v1.8.6 `FilesystemStore` (`nativelink-store/src/filesystem_store.rs`), `eviction_policy.max_bytes` tracks only `0o444` blobs in `content`, while `create_executable_variant` runs `std::fs::copy` to create `0o555` executable copies in sibling `content.exec` (uncounted by `evicting_map` and removed only by `ExecutableVariantRemover` when the primary digest is evicted, up to `2 * max_bytes` total). Because `ext4` has no Copy-on-Write reflinks, every `content.exec` copy consumes full physical blocks: the proposed **`450 GiB` (`483,183,820,800` B) CAS figure is strictly provisional**, as `450 GiB content + ~32 GiB work + ~4 GiB tmp = 486 GiB` leaves only ~374 GiB before `ENOSPC` (`os error 28`) and will exhaust the temporary disk once uncounted executable copies exceed ~374 GiB (~83% of a 450 GiB store). Start J21 at the conservative non-reflink `ext4` cap of **`240 GiB` (`257,698,037,760` B)** (`2 * 240 GiB + 36 GiB = 516 GiB <= ~860 GiB`, keeping ~344 GiB free even if 100% of cached blobs are executable; the 36 GiB work and tmp allowance dates from 8 slots, and four times that still fits); raise above 240 GiB toward the provisional 450 GiB target only after measuring `du -sB1 content content.exec` under test-only soak (keeping `content + content.exec + 36 GiB <= 85%` of `/mnt/ephemeral`) or switching `/mnt/ephemeral` to a verified CoW reflink filesystem (`xfs -m reflink=1`).

  ```sh
  sudo tee /etc/nativelink-ephemeral.conf >/dev/null <<'EOF'
  {
    "mountpoint": "/mnt/ephemeral",
    "min_bytes": 590558003200,
    "min_fs_bytes": 569083166720,
    "owner": "bduff",
    "fs_label": "nl_ephemeral",
    "worker_rel": "nativelink-linux-worker/v1.8",
    "ready_rel": "nativelink-linux-worker/.ready"
  }
  EOF
  sudo tee /usr/local/sbin/nativelink-ephemeral-init >/dev/null <<'PY'
  #!/usr/bin/env python3
  """Deterministic, fail-closed Azure Spot ephemeral NVMe initializer."""
  import argparse, json, os, pwd, subprocess, sys, tempfile
  from pathlib import Path

  PROTECTED_MOUNTS = {"/", "/boot", "/boot/efi", "/home", "/var", "/usr", "/etc"}
  PROTECTED_TYPES = {"lvm", "raid0", "raid1", "raid5", "raid10", "crypt"}
  AZURE_NVME_MODELS = {"Microsoft NVMe Direct Disk", "Microsoft NVMe Direct Disk v2"}
  AZURE_RESOURCE_LINKS = ("/dev/disk/azure/resource", "/dev/disk/cloud/azure_resource")
  DISPOSABLE_LABELS = {"", "Temporary Storage"}

  def plan_disk(disk, children, cfg):
      """Plan for one Azure local disk, or raise with the reason it must be left alone."""
      mountpoint = cfg["mountpoint"]
      fs_label = cfg["fs_label"]
      disk_path = disk.get("path") or f"/dev/{disk['name']}"
      size = int(disk.get("size") or 0)
      if size < int(cfg["min_bytes"]):
          raise RuntimeError(f"Ephemeral disk {disk_path} size {size} B is below required {cfg['min_bytes']} B")

      subtree = [disk]
      queue = list(children.get(disk["name"], []))
      while queue:
          node = queue.pop(0)
          subtree.append(node)
          queue.extend(children.get(node["name"], []))

      for node in subtree:
          for mp in (node.get("mountpoints") or []):
              if mp and mp != mountpoint:
                  raise RuntimeError(f"Ephemeral device {node.get('path') or node['name']} is mounted at {mp!r}; expected only {mountpoint!r}")

      parts = [n for n in subtree[1:] if (n.get("type") or "").lower() == "part"]
      if len(parts) > 1:
          raise RuntimeError(f"Refusing ephemeral disk {disk_path} with {len(parts)} partitions")

      for node in (disk, *parts):
          if (node.get("fstype") or "") == "ext4" and (node.get("label") or "") == fs_label:
              target = node.get("path") or f"/dev/{node['name']}"
              mps = {m for m in (node.get("mountpoints") or []) if m}
              return {"action": "verify_mounted" if mountpoint in mps else "fsck_and_mount", "device": target, "disk": disk_path, "size": size}

      for node in subtree:
          fstype = (node.get("fstype") or "").strip()
          label = (node.get("label") or "").strip()
          if fstype and label not in DISPOSABLE_LABELS:
              raise RuntimeError(f"Refusing to overwrite unexpected filesystem on {node.get('path') or node['name']} (fstype={fstype!r}, label={label!r})")
          if fstype and fstype not in ("ext4", "ntfs", "vfat") and label == "":
              raise RuntimeError(f"Refusing to overwrite unlabelled {fstype!r} on {node.get('path') or node['name']}")

      if any(mp for node in subtree for mp in (node.get("mountpoints") or [])):
          raise RuntimeError(f"Refusing to format {disk_path}: it holds a mounted file system")

      return {"action": "format_and_mount", "device": disk_path, "disk": disk_path, "size": size, "partitions": [n.get("path") or f"/dev/{n['name']}" for n in parts]}

  def plan_ephemeral(inv, cfg):
      devices = inv["blockdevices"]
      by_name = {d["name"]: d for d in devices}
      swap_paths = set(inv.get("swaps", []))
      resource_targets = set(inv.get("resource_targets", []))
      mountpoint = cfg["mountpoint"]

      children = {d["name"]: [] for d in devices}
      for d in devices:
          pk = d.get("pkname")
          if pk and pk in children:
              children[pk].append(d)

      def root_ancestor(name):
          seen = set()
          cur = name
          while cur in by_name and by_name[cur].get("pkname") and cur not in seen:
              seen.add(cur)
              parent = by_name[cur]["pkname"]
              if parent not in by_name:
                  break
              cur = parent
          return cur

      protected_disks = set()
      for d in devices:
          mps = {m for m in (d.get("mountpoints") or []) if m}
          dtype = (d.get("type") or "").lower()
          path = d.get("path") or f"/dev/{d['name']}"
          if (mps & PROTECTED_MOUNTS) or ("[SWAP]" in mps) or (path in swap_paths) or (dtype in PROTECTED_TYPES):
              protected_disks.add(root_ancestor(d["name"]))

      candidates = []
      for d in devices:
          if (d.get("type") or "").lower() != "disk":
              continue
          if d["name"] in protected_disks:
              continue
          path = d.get("path") or f"/dev/{d['name']}"
          model = (d.get("model") or "").strip()
          if path in resource_targets or model in AZURE_NVME_MODELS:
              candidates.append(d)

      if not candidates:
          raise RuntimeError("No Azure ephemeral local SSD candidate found; verify VM is Standard_F32ads_v7")

      plans, refusals = [], []
      for disk in sorted(candidates, key=lambda d: d["name"]):
          try:
              plans.append(plan_disk(disk, children, cfg))
          except RuntimeError as err:
              refusals.append(str(err))

      # A disk already mounted or labelled by us wins over a blank one, so a warm reboot
      # keeps its CAS even if the /dev/nvme* names moved.
      for action in ("verify_mounted", "fsck_and_mount", "format_and_mount"):
          for plan in plans:
              if plan["action"] != action:
                  continue
              if action != "verify_mounted" and any(mountpoint in (d.get("mountpoints") or []) for d in devices):
                  raise RuntimeError(f"{mountpoint} is already mounted from another device; refusing to prepare {plan['disk']}")
              return plan
      raise RuntimeError("; ".join(refusals))

  def live_inventory():
      raw = subprocess.check_output(
          ["lsblk", "-J", "-b", "-o", "NAME,PATH,PKNAME,SIZE,TYPE,FSTYPE,LABEL,MOUNTPOINTS,MODEL"],
          text=True,
      )
      doc = json.loads(raw)
      flat = []
      def walk(items, pk=None):
          for item in items:
              entry = dict(item)
              if pk and not entry.get("pkname"):
                  entry["pkname"] = pk
              kids = entry.pop("children", None) or []
              flat.append(entry)
              walk(kids, entry["name"])
      walk(doc.get("blockdevices") or [])
      swaps = []
      if Path("/proc/swaps").exists():
          for line in Path("/proc/swaps").read_text().splitlines()[1:]:
              if line.strip():
                  swaps.append(os.path.realpath(line.split()[0]))
      targets = []
      for link in AZURE_RESOURCE_LINKS:
          if os.path.exists(link):
              real = os.path.realpath(link)
              pk = subprocess.check_output(["lsblk", "-no", "PKNAME", real], text=True).strip().splitlines()
              targets.append("/dev/" + pk[0].strip() if pk and pk[0].strip() else real)
      return {"blockdevices": flat, "swaps": swaps, "resource_targets": targets}

  def apply_plan(plan, cfg):
      mp = Path(cfg["mountpoint"])
      dev = plan["device"]
      if plan["action"] == "format_and_mount":
          for child in plan["partitions"]:
              subprocess.run(["wipefs", "-a", child], check=True)
          subprocess.run(["wipefs", "-a", dev], check=True)
          subprocess.run(["partprobe", dev], check=True)
          subprocess.run(["udevadm", "settle"], check=True)
          subprocess.run(["mkfs.ext4", "-F", "-m", "0", "-O", "large_dir", "-L", cfg["fs_label"], dev], check=True)
      elif plan["action"] == "fsck_and_mount":
          rc = subprocess.run(["fsck.ext4", "-p", dev], check=False).returncode
          if rc not in (0, 1):
              raise RuntimeError(f"fsck.ext4 failed on {dev} with exit {rc}")
      if plan["action"] != "verify_mounted":
          mp.mkdir(parents=True, exist_ok=True)
          subprocess.run(["mount", "-t", "ext4", "-o", "noatime", dev, str(mp)], check=True)
      if os.stat(mp).st_dev == os.stat("/").st_dev:
          raise RuntimeError(f"{mp} shares st_dev with /; mount did not take effect")
      mounted_src = os.path.realpath(subprocess.check_output(["findmnt", "-n", "-o", "SOURCE", "--mountpoint", str(mp)], text=True).strip())
      if mounted_src != os.path.realpath(dev):
          raise RuntimeError(f"{mp} mounted {mounted_src}, expected {os.path.realpath(dev)}")
      features = subprocess.check_output(["tune2fs", "-l", mounted_src], text=True)
      if "large_dir" not in features:
          raise RuntimeError(f"{mounted_src} is missing required ext4 large_dir feature")
      vfs = os.statvfs(mp)
      fs_bytes = vfs.f_blocks * vfs.f_frsize
      if fs_bytes < int(cfg["min_fs_bytes"]):
          raise RuntimeError(f"{mp} capacity {fs_bytes} B is below {cfg['min_fs_bytes']} B")
      pw = pwd.getpwnam(cfg["owner"])
      os.chown(mp, 0, 0)
      os.chmod(mp, 0o755)
      worker_root = mp / cfg["worker_rel"]
      for sub in ("content", "tmp", "work"):
          target = worker_root / sub
          target.mkdir(parents=True, exist_ok=True)
      for cur in (worker_root.parent, worker_root, worker_root / "content", worker_root / "tmp", worker_root / "work"):
          os.chown(cur, pw.pw_uid, pw.pw_gid)
          os.chmod(cur, 0o755)
      # Only these subtrees are user-writable; the mount root stays root-owned.
      gate = mp / "bazel-gate"
      for cur in (gate, gate / "output", gate / "repo_cache", gate / "disk_cache"):
          cur.mkdir(parents=True, exist_ok=True)
          os.chown(cur, pw.pw_uid, pw.pw_gid)
          os.chmod(cur, 0o755)
      ready = mp / cfg["ready_rel"]
      with tempfile.NamedTemporaryFile("w", dir=ready.parent, delete=False) as tmp:
          tmp.write(json.dumps({"device": mounted_src, "fs_bytes": fs_bytes}) + "\n")
          tmp_name = tmp.name
      os.chown(tmp_name, pw.pw_uid, pw.pw_gid)
      os.chmod(tmp_name, 0o644)
      os.replace(tmp_name, ready)

  def main(argv=None):
      ap = argparse.ArgumentParser()
      ap.add_argument("--config", default="/etc/nativelink-ephemeral.conf")
      ap.add_argument("--plan-from-fixture", default="")
      ap.add_argument("--dry-run", action="store_true")
      args = ap.parse_args(argv)
      cfg = json.loads(Path(args.config).read_text())
      inv = json.loads(Path(args.plan_from_fixture).read_text()) if args.plan_from_fixture else live_inventory()
      plan = plan_ephemeral(inv, cfg)
      if args.plan_from_fixture or args.dry_run:
          print(json.dumps(plan, sort_keys=True))
          return 0
      apply_plan(plan, cfg)
      print(json.dumps(plan, sort_keys=True))
      return 0

  if __name__ == "__main__":
      try:
          raise SystemExit(main())
      except Exception as exc:
          print(f"nativelink-ephemeral-init: ERROR: {exc}", file=sys.stderr)
          raise SystemExit(1)
  PY
  sudo chmod 0755 /usr/local/sbin/nativelink-ephemeral-init
  sudo tee /etc/systemd/system/nativelink-ephemeral.service >/dev/null <<'EOF'
  [Unit]
  Description=Initialize disposable Azure Spot NVMe SSD for NativeLink worker
  DefaultDependencies=no
  After=local-fs.target systemd-udevd.service
  Before=systemd-user-sessions.service user@.service
  Conflicts=shutdown.target

  [Service]
  Type=oneshot
  RemainAfterExit=yes
  ExecStart=/usr/local/sbin/nativelink-ephemeral-init

  [Install]
  WantedBy=multi-user.target
  EOF
  sudo mkdir -p /etc/systemd/system/user@.service.d
  printf '[Unit]\nAfter=nativelink-ephemeral.service\nWants=nativelink-ephemeral.service\n' | sudo tee /etc/systemd/system/user@.service.d/50-nativelink-ephemeral.conf >/dev/null
  sudo systemctl daemon-reload
  sudo /usr/local/sbin/nativelink-ephemeral-init --dry-run
  sudo systemctl enable --now nativelink-ephemeral.service
  findmnt /mnt/ephemeral
  ls -la /mnt/ephemeral/nativelink-linux-worker /mnt/ephemeral/nativelink-linux-worker/v1.8
  df -h /mnt/ephemeral /
  ```

## G. Xcode (macOS)

Copied from a fleet Mac rather than downloaded: identical bundles at the exact paths the CI pin names, no Apple ID.

- [ ] Copy both Xcode bundles from a fleet Mac {#g1 who=claude hosts=mac}

  Over the LAN with your forwarded agent (`ssh -A <host>`):

  ```sh
  ssh -o StrictHostKeyChecking=accept-new anaplian.local 'tar -C /Applications -cf - Xcode-27.2.0.app Xcode-26.5.0.app' | tar -C /Applications -xf -
  ```

- [ ] Select, license, first launch, register {#g2 who=claude hosts=mac}

  Bazel locates Xcode only through LaunchServices, so `lsregister` is required.

  ```sh
  sudo ln -sfn /Applications/Xcode-27.2.0.app /Applications/Xcode.app
  sudo xcode-select -s /Applications/Xcode-27.2.0.app/Contents/Developer
  sudo xcodebuild -license accept; sudo xcodebuild -runFirstLaunch
  sudo env DEVELOPER_DIR=/Applications/Xcode-26.5.0.app/Contents/Developer xcodebuild -license accept
  sudo env DEVELOPER_DIR=/Applications/Xcode-26.5.0.app/Contents/Developer xcodebuild -runFirstLaunch
  LSREG=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
  $LSREG -f /Applications/Xcode-27.2.0.app; $LSREG -f /Applications/Xcode-26.5.0.app
  sudo DevToolsSecurity -enable
  sudo dseditgroup -o edit -a brianduff -t user _developer
  ```

  Verify. Expect `Xcode 27.2 / Build version 27B52`, `Xcode 26.5 / Build version 17F42`, and a first-launch status of 0:

  ```sh
  for v in 27.2.0 26.5.0; do env DEVELOPER_DIR=/Applications/Xcode-$v.app/Contents/Developer xcodebuild -version; done
  xcodebuild -checkFirstLaunchStatus; echo "first-launch status $?"
  ```

- [ ] Install the iOS 26.5 simulator runtime {#g3 who=claude hosts=mac}

  Skip on a 228 GB Mac unless a pipeline needs the runtime. With the selected Xcode from G2, download the iOS runtime (23F77, about 8 GB) and list installed runtimes:

  ```sh
  env DEVELOPER_DIR=/Applications/Xcode-26.5.0.app/Contents/Developer xcodebuild -downloadPlatform iOS
  env DEVELOPER_DIR=/Applications/Xcode-26.5.0.app/Contents/Developer xcrun simctl list runtimes
  ```

## H. GitHub access

Buildkite checks out over SSH as you, and release steps push tags with the same key. Each host has its own account key; the repos have no deploy keys.

### macOS

- [ ] Generate the host key {#h1 who=claude hosts=mac}

  ```sh
  test -f ~/.ssh/id_ed25519 || ssh-keygen -t ed25519 -N '' -C "brianduff@<host>" -f ~/.ssh/id_ed25519
  ssh-keyscan -t ed25519 github.com >> ~/.ssh/known_hosts
  ```

- [ ] Add the key to your GitHub account {#h2 who=laptop hosts=mac}

  ```sh
  gh auth refresh -h github.com -s admin:public_key   # only if the next line is refused for scope
  ssh <host> 'cat ~/.ssh/id_ed25519.pub' | gh ssh-key add - --title "<host>"
  ```

- [ ] Verify checkout access {#h3 who=claude hosts=mac}

  ```sh
  ssh -T git@github.com
  git ls-remote git@github.com:spinyfin/mono.git HEAD
  ```

  `ssh -T` greets you by user name (and exits 1, which is normal); `ls-remote` must print a commit.

- [ ] Sign `gh` in on the host {#h4 who=screen-sharing hosts=mac}

  In Terminal on the Mac (the token goes into the login keychain, which only the GUI session can read; over SSH `gh auth status` misreports it as invalid):

  ```sh
  gh auth login -h github.com -p ssh --skip-ssh-key -w
  ```

### Linux

- [ ] Generate the agent's key {#h5 who=claude hosts=beelink-ser,nuc11}

  As `buildkite-agent` (created by I8, now in section D):

  ```sh
  sudo -u buildkite-agent -H bash -c 'mkdir -p -m 700 ~/.ssh && { test -f ~/.ssh/id_ed25519 || ssh-keygen -q -t ed25519 -N "" -C "buildkite-agent@<host>" -f ~/.ssh/id_ed25519; } && ssh-keyscan -t ed25519 github.com >> ~/.ssh/known_hosts 2>/dev/null; cat ~/.ssh/id_ed25519.pub'
  ```

- [ ] Add it to your GitHub account {#h6 who=laptop hosts=beelink-ser,nuc11}

  From the laptop with GitHub key-management access, add the H5 public key if it is not already registered. Repeating with the same key makes no change.

  ```sh
  ssh <host> 'sudo cat /var/lib/buildkite-agent/.ssh/id_ed25519.pub' > /tmp/ci-agent-key.pub
  KEY=$(awk '{print $2}' /tmp/ci-agent-key.pub)
  gh api --paginate /user/keys --jq '.[].key' | awk '{print $2}' | grep -qxF "$KEY" || gh ssh-key add /tmp/ci-agent-key.pub --title '<host> buildkite-agent'
  ssh-keygen -lf /tmp/ci-agent-key.pub
  ```

- [ ] Verify {#h7 who=claude hosts=beelink-ser,nuc11}

  ```sh
  sudo -u buildkite-agent -H git ls-remote git@github.com:spinyfin/mono.git HEAD
  ```

- [ ] Sign `gh` in as the agent user {#h8 who=laptop hosts=beelink-ser,nuc11}

  From the laptop, sign in as the agent only if it has no valid login. Linux stores the token in the agent's home; it does not need a GUI keychain.

  ```sh
  ssh -t <host> 'sudo -u buildkite-agent -H gh auth status || sudo -u buildkite-agent -H gh auth login -h github.com -p ssh --skip-ssh-key -w'
  ssh <host> 'sudo -u buildkite-agent -H gh auth status'
  ```

## I. Buildkite agents

Agent tokens: one per host in the `flunge` org's cluster named `Default cluster`, described `<host> (Mac OS)` on a Mac or `<host> (Linux)` on Linux. I1 and I9 mint the token with `bk api` and write it straight to the host without displaying it. Never paste a token into a document or a ticket.

| Host type    | `macos-arm64` agents       | `bazel-any` agents                         | Notes                                                          |
| ------------ | -------------------------- | ------------------------------------------ | -------------------------------------------------------------- |
| Mac mini     | 2 (`<host>-1`, `<host>-2`) | 2 (`<host>-1-any`, `<host>-2-any`)         |                                                                |
| Mac Studio   | 4 (`spawn=4`)              | 2                                          | Raised on 2026-12-03: `macos-arm64` jobs waited 20 min at p95. |
| Linux worker | n/a                        | 1–2 normally; ethicsgradient 6 (`spawn=6`) | `os=linux,arch=amd64`                                          |

Start every new host's `bazel-any` agents on `queue=bazel-any-test`, smoke-test, then go live.

### macOS

- [ ] Create an agent token for `<host>` {#i1 who=claude hosts=mac}

  From the laptop, mint a Default-cluster token described `<host> (Mac OS)` and write it straight to the host. If the staging file is already present, print its length and skip. If I2 has already consumed it into the agent config, skip rather than minting a second token. The Agents › Default cluster › Agent Tokens UI is a fallback only when `bk` cannot create a token; pipe that value the same way and never print it. Repeating this replaces only the staging file. I2 consumes it.

  ```sh
  # Laptop
  set -euo pipefail
  HOST='<host>'
  CLUSTER=$(bk api /clusters | jq -er '.[] | select(.name=="Default cluster") | .id')
  test -n "$CLUSTER"
  if ssh "$HOST" 'test -s ~/.buildkite-agent-token'; then
    ssh "$HOST" 'wc -c < ~/.buildkite-agent-token'
  elif ssh "$HOST" 'test -s /opt/homebrew/etc/buildkite-agent/buildkite-agent.cfg'; then
    echo 'I1 already consumed; I2 will reuse the existing config token'
  else
    bk api -X POST "/clusters/${CLUSTER}/tokens" \
      -d "{\"description\":\"${HOST} (Mac OS)\"}" \
      | jq -er '.token' \
      | ssh "$HOST" 'umask 077; cat > ~/.buildkite-agent-token; test -s ~/.buildkite-agent-token && wc -c < ~/.buildkite-agent-token'
  fi
  ```

- [ ] Write the two agent configs {#i2 who=claude hosts=mac}

  Agent names are fixed instead of `%hostname`.

  ```sh
  D=/opt/homebrew/etc/buildkite-agent
  if [ -s ~/.buildkite-agent-token ]; then T=$(cat ~/.buildkite-agent-token); else T=$(sed -n 's/^token="\(.*\)"$/\1/p' /opt/homebrew/etc/buildkite-agent/buildkite-agent.cfg); fi
  [ -n "$T" ] || { echo "Complete I1 first"; exit 1; }
  mkdir -p $D/hooks /opt/homebrew/var/buildkite-agent/builds /opt/homebrew/var/buildkite-agent/plugins /opt/homebrew/var/log
  touch /opt/homebrew/var/buildkite-agent/builds/.metadata_never_index
  cat > $D/buildkite-agent.cfg <<EOF
  token="$T"
  name="<host>-%spawn"
  spawn=$(case "$(sysctl -n hw.model)" in Mac17,14) echo 4;; *) echo 2;; esac)
  tags="queue=macos-arm64,os=darwin,arch=arm64"
  build-path="/opt/homebrew/var/buildkite-agent/builds"
  hooks-path="/opt/homebrew/etc/buildkite-agent/hooks"
  plugins-path="/opt/homebrew/var/buildkite-agent/plugins"
  EOF
  sed -e 's/%spawn"/%spawn-any"/' -e 's/^spawn=.*/spawn=2/' -e 's/queue=macos-arm64/queue=bazel-any-test/' $D/buildkite-agent.cfg > $D/buildkite-agent-bazel-any.cfg
  chmod 600 $D/*.cfg; rm -f ~/.buildkite-agent-token
  ```

  The command sets four macOS agents on Mac Studios and two elsewhere; the test queue always has two. Mac agents stay at the default priority on `bazel-any` (do not add `priority=` here; Linux agents set `priority=10` so `bazel-any` jobs prefer Linux first). Verify without printing the token:

  ```sh
  grep -E '^(name|spawn|tags)=' /opt/homebrew/etc/buildkite-agent/*.cfg
  ```

  Repeat configuration only while the agent is stopped; it deliberately returns the new agent to the test queue. Do not run with shell tracing enabled: the token must remain secret.

- [ ] Write the environment hook {#i3 who=claude hosts=mac}

  `rbe.dubh.org` is deliberate: Bazel under the agent has no Local Network permission, and Tailscale addresses do not need it. `CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1` makes CI fail closed if the fseventsd watchdog (K4) is missing.

  ```sh
  cat > /opt/homebrew/etc/buildkite-agent/hooks/environment <<'EOF'
  #!/bin/bash
  # Sourced before every job on this host.
  # Comment the next line out to make this host build locally (from the next job).
  export CI_BAZEL_REMOTE_EXECUTOR="grpc://rbe.dubh.org:50051"
  export CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1
  EOF
  chmod 755 /opt/homebrew/etc/buildkite-agent/hooks/environment
  ```

  The `pre-checkout` and `pre-command` hooks are installed by the volume probe (K5).

  ```sh
  cat /opt/homebrew/etc/buildkite-agent/hooks/environment
  ```

- [ ] Write the two LaunchAgents {#i4 who=claude hosts=mac}

  Stage two LaunchAgents outside `~/Library/LaunchAgents`, so a reboot cannot start CI before J, K and M finish. I5/I6 install and load them later. Do not use `brew services start buildkite-agent@3`, which rewrites the first plist.

  ```sh
  python3 - <<'PY'
  from pathlib import Path
  import plistlib
  stage = Path.home() / 'buildkite-staged'
  stage.mkdir(exist_ok=True)
  for suffix in ('', '-bazel-any'):
      label = 'homebrew.mxcl.buildkite-agent@3' + suffix
      job = dict(Label=label, ProgramArguments=['/opt/homebrew/bin/buildkite-agent', 'start', '--config', '/opt/homebrew/etc/buildkite-agent/buildkite-agent' + suffix + '.cfg'], EnvironmentVariables={'PATH': '/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin'}, ProcessType='Interactive', RunAtLoad=True, KeepAlive={'SuccessfulExit': False}, StandardOutPath='/opt/homebrew/var/log/buildkite-agent' + suffix + '.log', StandardErrorPath='/opt/homebrew/var/log/buildkite-agent' + suffix + '.log')
      path = stage / (label + '.plist')
      path.write_bytes(plistlib.dumps(job))
      print(path, job['ProgramArguments'])
  PY
  plutil -lint ~/buildkite-staged/*.plist
  ```

### Linux

- [ ] Create an agent token {#i9 who=claude hosts=beelink-ser,nuc11}

  From the laptop, mint a Default-cluster token described `<host> (Linux)` and write it straight to the host. If the staging file is already present, print its length and skip. If I10 has already consumed it into the agent config, skip rather than minting a second token. The Agents › Default cluster › Agent Tokens UI is a fallback only when `bk` cannot create a token; pipe that value the same way and never print it. Repeating this replaces only the staging file. I10 consumes it.

  ```sh
  # Laptop
  set -euo pipefail
  HOST='<host>'
  CLUSTER=$(bk api /clusters | jq -er '.[] | select(.name=="Default cluster") | .id')
  test -n "$CLUSTER"
  if ssh "$HOST" 'test -s ~/.buildkite-agent-token'; then
    ssh "$HOST" 'wc -c < ~/.buildkite-agent-token'
  elif ssh "$HOST" 'sudo test -s /etc/buildkite-agent/buildkite-agent.cfg'; then
    echo 'I9 already consumed; I10 will reuse the existing config token'
  else
    bk api -X POST "/clusters/${CLUSTER}/tokens" \
      -d "{\"description\":\"${HOST} (Linux)\"}" \
      | jq -er '.token' \
      | ssh "$HOST" 'umask 077; cat > ~/.buildkite-agent-token; test -s ~/.buildkite-agent-token && wc -c < ~/.buildkite-agent-token'
  fi
  ```

- [ ] Write the agent config and environment hook {#i10 who=laptop hosts=beelink-ser,nuc11}

  Replace `<agent-count>` with the count from the I table, sized by RAM (a rustc can peak at 2–3 GB). On a host that also runs a worker, `ethicsgradient` (60 GB) runs `spawn=6` with the agent cgroup capped at `28G`/`32G`, while `headcrash` runs `spawn=2` because it also hosts the hub. `priority=10` gives Linux agents higher priority than Mac agents (which stay at the default) so Buildkite hands `bazel-any` jobs to Linux first and only spills to Macs when every Linux agent is busy.

  ```sh
  sudo install -d -o buildkite-agent -g buildkite-agent /etc/buildkite-agent/hooks /var/lib/buildkite-agent/builds /var/lib/buildkite-agent/plugins
  if [ -s ~/.buildkite-agent-token ]; then T=$(cat ~/.buildkite-agent-token); else T=$(sudo sed -n 's/^token="\(.*\)"$/\1/p' /etc/buildkite-agent/buildkite-agent.cfg); fi
  [ -n "$T" ] || { echo "Complete I9 first"; exit 1; }
  sudo tee /etc/buildkite-agent/buildkite-agent.cfg >/dev/null <<EOF
  token="$T"
  name="<host>-%spawn"
  spawn=<agent-count>
  priority=10
  tags="queue=bazel-any-test,os=linux,arch=amd64"
  tags-from-host=false
  build-path="/var/lib/buildkite-agent/builds"
  hooks-path="/etc/buildkite-agent/hooks"
  plugins-path="/etc/buildkite-agent/plugins"
  EOF
  sudo tee /etc/buildkite-agent/hooks/environment >/dev/null <<'EOF'
  #!/bin/bash
  export CI_BAZEL_REMOTE_EXECUTOR="grpc://rbe.local:50051"
  # CI_LINUX_SANDBOX_STATUS_URLS is not exported by any Linux agent hook today; set it once the fleet-wide gate in J15 is enabled.
  EOF
  sudo chown buildkite-agent:buildkite-agent /etc/buildkite-agent/buildkite-agent.cfg /etc/buildkite-agent/hooks/environment
  sudo chmod 600 /etc/buildkite-agent/buildkite-agent.cfg; sudo chmod 755 /etc/buildkite-agent/hooks/environment
  rm -f ~/.buildkite-agent-token
  ```

  Use `arch=amd64` (empiricist's agents historically registered the typo `arg=amd64`).

  **No Linux agent hook exports `CI_LINUX_SANDBOX_STATUS_URLS` today** (as of 2026-12-09), so the check below is expected to print `Not exported today (expected)`. Run from the laptop (the source host may require its sudo password); this prints only the map if present, never a token. Once the fleet-wide gate is enabled, J15 adds the new worker after its reporter is healthy.

  ```sh
  ssh -t empiricist "sudo grep '^export CI_LINUX_SANDBOX_STATUS_URLS=' /etc/buildkite-agent/hooks/environment || echo 'Not exported today (expected)'"
  ```

  If the source has no map, do not enable the gate for an incomplete subset of the fleet: retain the unset state until every active reporter is installed and verified as described in `.buildkite/linux-agents-runbook.md`. If it has a map, on the new host replace the placeholder with that complete JSON map:

  ```sh
  MAP='<active-worker-JSON-map>' sudo --preserve-env=MAP python3 - <<'PY'
  import json, os, shlex
  from pathlib import Path
  value = json.loads(os.environ['MAP'])
  assert isinstance(value, dict) and value
  p = Path('/etc/buildkite-agent/hooks/environment')
  lines = [x for x in p.read_text().splitlines() if not x.lstrip('# ').startswith(('export CI_LINUX_SANDBOX_STATUS_URLS=', 'CI_LINUX_SANDBOX_STATUS_URLS='))]
  line = 'export CI_LINUX_SANDBOX_STATUS_URLS=' + shlex.quote(json.dumps(value, sort_keys=True))
  p.write_text('\n'.join(lines + [line]) + '\n')
  print(line)
  PY
  ```

  ```sh
  sudo grep -E '^(name|spawn|tags)=' /etc/buildkite-agent/buildkite-agent.cfg
  ```

  Repeat configuration only while the agent is stopped; it deliberately returns the new agent to the test queue. Do not run with shell tracing enabled: the token must remain secret.

- [ ] Limit the agent's resources on a host that also runs a worker {#i11 who=claude hosts=beelink-ser,nuc11}

  Choose absolute limits so agent + worker + OS fit in RAM (headcrash uses 16G/20G; ethicsgradient uses 28G/32G; do not copy those limits to a NUC). The following writes only the coordinator drop-in, including commented or missing settings, without editing the repository template.

  ```sh
  HIGH='<agent-soft-GiB>' MAX='<agent-hard-GiB>'
  case "$HIGH:$MAX" in *[!0-9:]*|:*) echo 'Set both GiB values first'; exit 1;; esac
  [ "$HIGH" -gt 0 ] && [ "$MAX" -ge "$HIGH" ] || exit 1
  sudo mkdir -p /etc/systemd/system/buildkite-agent.service.d
  printf '[Service]\nMemoryHigh=%sG\nMemoryMax=%sG\nNice=10\nCPUWeight=20\nIOWeight=20\n' "$HIGH" "$MAX" | sudo tee /etc/systemd/system/buildkite-agent.service.d/50-coordinator.conf
  sudo systemctl daemon-reload
  systemctl show buildkite-agent -p MemoryHigh -p MemoryMax -p Nice -p CPUWeight -p IOWeight
  ```

## J. NativeLink remote-execution worker

### Hub at-rest compression maintenance window

The Linux gated release carries the separate hub artifact `1.8.6+spinyfin.c19612069f4c` together with `hub.json5`, rendered `hub.env` (from `nativelink/release/hub.json`), `worker-slots-exporter.py`, and `grafana/alerting/nativelink-hub.yaml`. It ships inert until the repo owner approves the independent **"Roll out NativeLink hub `<version>`?"** Buildkite gate (`nativelink-hub-deploy`) after reviewing the candidate canary and gated release tests ([hub release procedure](../nativelink/release/README.md#hub-zstd-cas-rollout)). Automatic worker rollout does not install or restart the hub; repository validation does not run a release or contact hosts.

The hub routes digests below 1 MiB to a 300 GB small CAS and all others to a large CAS, both zstd over filesystem with compressed passthrough. New `cas-zstd-small-{content,tmp,stage}-v1` and `cas-zstd-large-{content,tmp,stage}-v1` directories on `/mnt/cache` start cold. AC is 20 GB at the same path. Client/worker compression flags and slots stay unchanged. One-time removals of obsolete directories (such as legacy raw `cas-content`, `cas-content.exec`, `cas-tmp`) are declared explicitly under `data_retirements` in `nativelink/release/hub.json`, printed and validated by `hub_install.py preflight`, deleted by `hub_install.py` after stopping the hub, and recorded under `applied_retirements` in `hub-release-state.json` so they run at most once. Active `ac-content` and `cas-zstd-{small,large}-*` directories are never removed unless `allow_active_reset: true` is explicitly declared.

`hub.env` (including `NL_HUB_CAS_LARGE_MAX_BYTES=3400000000000` and any optional `health_env` overrides) is rendered from `nativelink/release/hub.json` rather than edited by hand on headcrash. Before stopping the hub, `hub_install.py preflight` checks the live disk budget on `/mnt/cache` (crediting declared `data_retirements` as freed, reserving 4 GiB for zstd upload staging and 5% free space, and automatically checking `st_dev` against headcrash's 150 GB worker store on `/mnt/ssd`), verifies `hub.env` will not drop unmanaged host-only keys, and fails closed if any check does not pass. NativeLink already rounds each file to 4 KiB for capacity accounting; do not apply a second small-file inflation factor. The metrics update requires the matching hub binary and exporter plus a hub restart through the gated rollout.

Expect input reuploads, completeness-checking misses, more execution and slower early builds as both partitions warm. Do not clear local Bazel or worker caches. First rollout must measure small-blob survival for at least 24 hours, AC hit rate, and hub CPU against the #2641-only build under a comparable workload. Byte-for-byte tests prove passthrough correctness but not these production outcomes. Per-store lookup hits, misses and served bytes come from the hub's [`store-lookups` metrics](https://github.com/spinyfin/mono/blob/c619f0c9fc91f8f4e1d127b497b7b50202c1a2ef/tools/remote-execution/nativelink/patches/store-lookups.md). Per-store mutation events and block-rounded occupancy come from NativeLink native cache-events metrics, while the exporter reports whole-volume statvfs usage; aggregate logical insert/eviction bytes are not physical compressed disk use.

If post-start health, worker re-registration, `release-probe`, or the live ByteStream watch window fails, `hub_install.py` automatically stops the hub, restores the saved binary, `hub.json5`, `hub.env`, and exporter together, and restarts the previous release. For manual recovery of an interrupted rollout or an intentional rollback after commit, run `controller.py rollback-hub` as `nativelink-publisher` on headcrash ([Rollback and recovery](../nativelink/release/README.md#roll-back-or-recover-an-interruption)). When a rollout retired CAS directories via `data_retirements` before failing or rolling back, rollback restores the previous binary and config on a cold cache.

Workers are deployed and upgraded automatically by the release pipeline (`tools/remote-execution/nativelink/release/README.md`): main builds the pinned fork worker for `darwin-arm64` and `linux-x86_64`, signs the Mac binary with the Developer ID identity, and a successful release build deploys it to every host in `release/hosts.json` from the `nativelink-publisher` account on headcrash. The rollout requires every inventoried host to be reachable, to match its declared settings, and to be registered with the scheduler before it drains anything. So a new host is first installed by hand from a release artifact (J1–J7 on a Mac, J10–J16 on Linux), then added to `hosts.json` (J8, J17) so later releases cover it. Never restart the hub for this: a restart fails every build in flight. The first signed fleet rollout completed on all twelve hosts on 2026-12-08.

Worker deploys remain serialized. Admission depends only on installed worker versions: an unfinished, failed or cancelled newer build does not block an older release. An automatic rollout cleanly skips a fleet entirely at the requested release or entirely newer; a manually approved no-op fails with `Nothing was deployed:`. If only some workers run a newer release and the others are at or below the requested release, deployment is refused rather than skipping or downgrading those workers. Two consecutive failed or interrupted automatic attempts stop further automatic deploys. Recover any pending host and fix the cause; then run `python3 /absolute/mono/tools/remote-execution/nativelink/release/worker_policy.py clear-failures` as `nativelink-publisher` on headcrash, or complete a successful manually approved rollout. The **NativeLink worker rollout failed** Grafana alert reports failures for 24 hours through the existing Buildkite metrics exporter. Before the worker deploy job can start, its release-metadata dependency provisions the rule using the existing Grafana installer; a provisioning failure blocks worker deployment. This never restarts the NativeLink hub.

For the worker kill switch, set `NATIVELINK_WORKER_AUTO_ROLLOUT=0` in the Buildkite pipeline environment and trigger a fresh release with `NATIVELINK_RELEASE=1`; new releases regain the worker approval block. Already uploaded automatic jobs retain their mode, so cancel queued ones during an incident. Set it back to `1` to resume automatic workers. The separate hub approval gate always remains manual. See [automatic rollout recovery and alert activation](../nativelink/release/README.md#automatic-worker-rollouts).

Slots: start at the value for the host's class and raise only after a day of real traffic on the Workers dashboard (throughput still rising at full load, nothing failing). A changed plist takes effect only after `launchctl bootout` + `bootstrap`; a kickstart keeps the old values. After the host is in `hosts.json`, change slots only through `hosts.json` and the gated rollout.

| Host class                | Starting slots                                                                                     | Store cap                                                                       | Notes                                                                                                                                     |
| ------------------------- | -------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| 10-core M4 mini, 16 GB    | 12                                                                                                 | 40 GB (25 GB on a full 228 GB disk)                                             |                                                                                                                                           |
| 12-core M6 mini, 16 GB    | 10                                                                                                 | 40 GB                                                                           | class start stays 10 (rascal and arbitrary stay there); determinist runs 12; determinist was cut from 18 on 2026-12-02                    |
| 18-core Mac Studio, 64 GB | 22, then 28                                                                                        | 40 GB                                                                           | cores are the limit, not memory                                                                                                           |
| Linux                     | by RAM: reserve 3 GiB OS + 2 GiB/agent (+ 8 GiB on headcrash), then 1 slot per 2 GiB (matches J14) | 150 GB                                                                          | headcrash 16, empiricist 20, zoologist 3, diziet 3, ethicsgradient 24 (J14 36G/40G exception)                                             |
| Azure Spot `F32ads_v7`    | 32 (1 per physical core; 0 Buildkite agents; fixed `MemoryHigh=112G`, `MemoryMax=120G`)            | 240 GiB initial ext4 (`257698037760` B); 450 GiB (`483183820800` B) provisional | `/mnt/ephemeral` one 880 GiB disposable NVMe disk; non-reflink ext4 duplicates uncounted `content.exec` up to `2x` `max_bytes` (F11, J21) |

### macOS

- [ ] Fetch the signed worker from the latest release {#j1 who=laptop hosts=mac}

  On the laptop, use the Buildkite build's Artifacts tab to download `nativelink-artifacts/<build>-<commit>/darwin-arm64.tar.gz` and its `.sha256` from an approved release build. This browser download uses laptop credentials; no `bk` installation or token is needed on the new Mac. Keep the original basenames together in `~/Downloads/nativelink-release`. Then:

  ```sh
  ssh <host> 'mkdir -p ~/nativelink-download'
  scp ~/Downloads/nativelink-release/darwin-arm64.tar.gz ~/Downloads/nativelink-release/darwin-arm64.tar.gz.sha256 <host>:nativelink-download/
  ssh <host> 'cd ~/nativelink-download && shasum -a 256 -c darwin-arm64.tar.gz.sha256 && python3 ~/mono-re/tools/remote-execution/nativelink/release/bundle.py unpack darwin-arm64.tar.gz "$(cut -d " " -f1 darwin-arm64.tar.gz.sha256)" ~/nativelink-stage && cat ~/nativelink-stage/manifest.json'
  ```

  The bundle unpacker checks every manifest entry and rejects a different release at an existing destination. Use a new staging directory for a different release. J2 verifies the Developer ID signature before installation.

- [ ] Install the worker binary with the verifying installer {#j2 who=claude hosts=mac}

  A fresh Mac lacks Apple's Developer ID G2 intermediate, which the signed worker's chain needs; install it into the System keychain first (done by hand on gravitas and killingtime, 2026-12-06):

  ```sh
  curl -fsSO https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer
  sudo security add-certificates -k /Library/Keychains/System.keychain DeveloperIDG2CA.cer; rm DeveloperIDG2CA.cer
  ```

  ```sh
  mkdir -p ~/nativelink ~/Library/Logs/nativelink ~/Library/LaunchAgents
  export BOSS_DEVELOPER_TEAM_ID=6ZYE3S7J62
  bash ~/mono-re/tools/remote-execution/nativelink/install-macos-worker.sh ~/nativelink-stage/nativelink
  ~/nativelink/nativelink --version; codesign -dv ~/nativelink/nativelink 2>&1 | grep -E '^Identifier|TeamIdentifier'
  ```

  Expect `nativelink 1.8.6+spinyfin.c19612069f4c`, `Identifier=com.brianduff.nativelink`, `TeamIdentifier=6ZYE3S7J62`. The installer refuses a loaded LaunchAgent and leaves the previous binary on any verification failure.

- [ ] Install the worker config and plist with this host's values {#j3 who=claude hosts=mac}

  Run on the Mac. Choose slots and store cap from the J table and the writable data path from F. This parses the plist before replacing string values: a global text replacement of `WORKER_NAME` would also corrupt the `NL_WORKER_NAME` key. Save the same settings for the inventory PR in J8. Use only for initial setup while the worker is stopped; later changes go through N2.

  ```sh
  HOST='<host>' SLOTS='<slots>' CAP='<store-cap-bytes>' DATA='<absolute-worker-data-path>' python3 - <<'PY'
  import json, os, plistlib, shutil
  from pathlib import Path
  home = Path.home()
  source = home / 'mono-re/tools/remote-execution/nativelink'
  dest = home / 'nativelink'
  host = dict(name=os.environ['HOST'], platform='darwin-arm64', user='brianduff', home=str(home), hub_host='rbe.local', slots=int(os.environ['SLOTS']), store_cap=int(os.environ['CAP']), data=os.environ['DATA'], log_max_bytes=33554432, log_backups=8)
  assert host['slots'] > 0 and host['store_cap'] > 0 and Path(host['data']).is_absolute()
  def values(value):
      if isinstance(value, dict): return {key: values(item) for key, item in value.items()}
      if isinstance(value, list): return [values(item) for item in value]
      return value.replace('USER_HOME', str(home)) if isinstance(value, str) else value
  job = values(plistlib.loads((source / 'com.brianduff.nativelink.plist').read_bytes()))
  job['EnvironmentVariables'].update(NL_WORKER_NAME=host['name'], NL_HUB_CLIENT_ADDRESS='rbe.local:50051', NL_HUB_WORKER_ADDRESS='rbe.local:50061', NL_WORKER_HOME=str(dest), NL_WORKER_DATA=host['data'], NL_WORKER_SLOTS=str(host['slots']), NL_WORKER_STORE_MAX_BYTES=str(host['store_cap']))
  dest.mkdir(exist_ok=True)
  Path(host['data']).mkdir(parents=True, exist_ok=True)
  for name in ('worker-macos.json5', 'action-env.sh'):
      shutil.copy2(source / name, dest / name)
  (dest / 'action-env.sh').chmod(0o755)
  for name in ('xcode-strict', '.metadata_never_index'): (dest / name).touch()
  (home / 'Library/LaunchAgents/com.brianduff.nativelink.plist').write_bytes(plistlib.dumps(job))
  (dest / 'bootstrap-host.json').write_text(json.dumps(host, indent=2) + '\n')
  print(json.dumps(job['EnvironmentVariables'], indent=2))
  PY
  plutil -lint ~/Library/LaunchAgents/com.brianduff.nativelink.plist
  ```

- [ ] Check the Xcode wrapper before any action runs {#j4 who=claude hosts=mac}

  With `xcode-strict` an action fails outright when its Xcode is missing.

  ```sh
  env -i XCODE_VERSION_OVERRIDE=27.2.0.27B52 APPLE_SDK_PLATFORM=MacOSX APPLE_SDK_VERSION_OVERRIDE=27.2 ~/nativelink/action-env.sh /usr/bin/env | grep -E 'DEVELOPER_DIR|SDKROOT'
  env -i XCODE_VERSION_OVERRIDE=26.5.0.17F42 ~/nativelink/action-env.sh /usr/bin/env | grep DEVELOPER_DIR
  ```

- [ ] Privacy grants for the worker {#j5 who=screen-sharing hosts=mac}

  Three separate grants. Developer ID signing keeps the identity stable across releases, so these should survive upgrades; every rollout re-checks Local Network on every Mac and, after each Mac's deploy, measures whether the Developer Tools grant is held (N8).
  1. **Developer Tools**: this is what stops macOS from security-assessing every executable the worker's actions run. Actions compile and run thousands of freshly built binaries; without the grant `syspolicyd` and `XprotectService` assess each one the first time it runs, and a Mac can burn tens of CPU-hours of `XprotectService` that way (measured on the fleet on 2026-12-10). It is a per-Mac Privacy & Security grant that has no command-line equivalent without MDM, so it needs the GUI (Screen Sharing):
     1. Run the command block at the end of this step over SSH, so the Developer Tools list exists.
     2. Open System Settings › Privacy & Security › Developer Tools and click **+**.
     3. In the file picker press ⌘⇧G (Go to Folder), type `/Users/brianduff/nativelink/nativelink` and press Return, select `nativelink`, click **Open**, and authenticate if asked.
     4. Make sure the `nativelink` row's switch is on. Remove any older ad-hoc `nativelink` entry first.
     5. **Restart the worker** so its process picks the grant up (an already-running worker keeps assessing): `launchctl kickstart -k gui/$(id -u)/com.brianduff.nativelink`. Drain the host first if it is carrying builds.
     6. Check: `ps axo pcpu,time,comm -r | head` should no longer show `syspolicyd` or `XprotectService` near the top while builds run. On **headcrash as nativelink-publisher**, run `sudo -u nativelink-publisher -H python3 -B /absolute/mono/tools/remote-execution/nativelink/release/controller.py check-developer-tools --host <host> --release /Users/brianduff/nativelink/releases/<build>-<commit> --identity <deploy key> --known-hosts <pinned known_hosts> --team 6ZYE3S7J62` to measure the installed worker (three fresh-executable batches; read N8 for what it reports). Prepare the deploy identity and pinned known_hosts using [release recovery instructions](../nativelink/release/README.md#roll-back-or-recover-an-interruption).
  2. **Local Network**: run the one-time grant helper from your laptop while watching the Mac's screen, and click **Allow** when told. It runs the signed binary from the staged release under a temporary LaunchAgent and only succeeds when that binary opens a TCP connection to the hub. A plain `nc`/SSH test proves nothing for the worker's identity.

     ```sh
     python3 -B <mono checkout>/tools/remote-execution/nativelink/release/controller.py grant-local-network \
       --host <host> --release /Users/brianduff/nativelink/releases/<build>-<commit> \
       --identity <deploy key> --known-hosts <pinned known_hosts> --team 6ZYE3S7J62
     ```

     The same check can run on the host itself from the staged release:

     ```sh
     ssh -t <host> 'python3 -B ~/nativelink/releases/<build>-<commit>/runtime/install.py grant_local_network ~/nativelink/releases/<build>-<commit> <host> 6ZYE3S7J62'
     ```

     Grants used to land on the wrong binary because the signed and ad-hoc builds shared one Mach-O UUID; mono#4418 gave the signed build a unique UUID, so a grant to an old ad-hoc `nativelink` entry does not count. If the release has not been staged on this host yet (a fresh host), approve the worker's first start (J6) and click **Allow** on the prompt, or turn `com.brianduff.nativelink` on under Privacy & Security › Local Network; remove stale `nativelink` rows first. Until it is allowed the log shows `No route to host (os error 65)` twice a second.

  3. **Removable volumes / Full Disk Access**, only if the store (`NL_WORKER_DATA`) or a cache is on an external disk: Full Disk Access › **+** › `/Users/brianduff/nativelink/nativelink`. On the Macs with `/Volumes/build-storage`, macOS has also shown removable-volume prompts naming `nativelink` although its store is internal (guess: actions run as its children and touch the output bases); answer **Allow** and check Files and Folders › nativelink › Removable Volumes. A durable pre-grant for this case is not yet worked out. Never grant Full Disk Access to a shell or interpreter.

  The command portion of Developer Tools setup, on the Mac:

  ```sh
  sudo spctl developer-mode enable-terminal
  codesign -dv ~/nativelink/nativelink 2>&1 | grep -E '^Identifier|TeamIdentifier'
  ```

  The privacy switches still require the GUI. On a fresh host, keep that GUI open into J6 to answer the first-start Local Network prompt; the successful J6 connection is the completion check for that grant.

- [ ] Start the worker {#j6 who=claude hosts=mac}

  At a moment with nothing running in the `mono` pipelines (it takes real actions as soon as it registers):

  ```sh
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.brianduff.nativelink.plist
  sleep 10; grep -a 'Worker registered with scheduler' ~/Library/Logs/nativelink/nativelink.log | tail -1 | cut -c1-160
  tail -n 20 ~/Library/Logs/nativelink/nativelink.log | grep -ac 'os error 65'
  ```

  Expect a `Worker registered` line, then `0`.

- [ ] Gate: a build on `<host>` alone {#j7 who=laptop hosts=mac}

  From a mono checkout of main on the laptop. `worker-host` selects this worker for actions that execute. Preserve Bazel's caches; a cached result does not establish new runtime evidence. Inspect the execution summary and worker log alongside the result.

  ```sh
  bazel test //tools/test-sandbox/... --remote_default_exec_properties=worker-host=<host> 2>&1 | tail -6
  bazel build //tools/boss/engine/core:engine --remote_default_exec_properties=worker-host=<host> 2>&1 | tail -4
  # On <host>
  grep -acE 'Library not loaded|executable-variant copy failed|clonefile unavailable for executables|not installed here' ~/Library/Logs/nativelink/nativelink.log
  ps axo pcpu,comm -r | head -5
  ```

  Expect both to pass remotely, `0` from the grep, and no `syspolicyd`/`XprotectService` near the top (if they are, the Developer Tools grant in J5 is missing: N8).

### Linux

- [ ] Let the worker's user services start at boot {#j10 who=claude hosts=linux}

  The worker and the sandbox units are systemd **user** units of `bduff`; without lingering they start only when someone logs in.

  ```sh
  sudo loginctl enable-linger bduff
  loginctl show-user bduff -p Linger
  ```

- [ ] Fetch the Linux worker binary {#j11 who=laptop hosts=beelink-ser,nuc11}

  On the laptop, download `linux-x86_64.tar.gz` and its `.sha256` from an approved release build's Artifacts tab into `~/Downloads/nativelink-release`. It must be the Ubuntu 26.04 x86_64 build; the upstream musl binary cannot resolve `.local` names. This uses laptop Buildkite credentials, not a missing CLI/token on the new host.

  ```sh
  ssh <host> 'mkdir -p ~/nativelink-download ~/nativelink'
  scp ~/Downloads/nativelink-release/linux-x86_64.tar.gz ~/Downloads/nativelink-release/linux-x86_64.tar.gz.sha256 <host>:nativelink-download/
  ssh <host> 'cd ~/nativelink-download && sha256sum -c linux-x86_64.tar.gz.sha256 && python3 ~/mono-re/tools/remote-execution/nativelink/release/bundle.py unpack linux-x86_64.tar.gz "$(cut -d " " -f1 linux-x86_64.tar.gz.sha256)" ~/nativelink-stage'
  ssh <host> 'install -m 755 ~/nativelink-stage/nativelink ~/nativelink/nativelink && ~/nativelink/nativelink --version'
  ```

  Expect `nativelink 1.8.6+spinyfin.c19612069f4c`. Repeating the same bootstrap release is safe while the worker is stopped. Once inventoried, use N1 instead of copying a binary.

- [ ] Write `worker.json5` for this host {#j13 who=claude hosts=beelink-ser,nuc11}

  As `bduff`, choose the F7 path, slots and cap. Use the repository renderer so the sandbox, Linux routing and compression match release behavior. This overwrites only the initial config and saves its inventory record. After J17, use N2 for changes.

  ```sh
  HOST='<host>' SLOTS='<slots>' CAP='150000000000' DATA='<absolute-worker-data-path>' python3 - <<'PY'
  import json, os, sys
  from pathlib import Path
  home = Path.home()
  source = home / 'mono-re/tools/remote-execution/nativelink'
  sys.path.insert(0, str(source / 'release'))
  import config
  name = os.environ['HOST']
  host = dict(name=name, platform='linux-x86_64', user='bduff', home=str(home), hub_host='127.0.0.1' if name == 'headcrash' else 'rbe.local', remote_cache_compression=name != 'headcrash', slots=int(os.environ['SLOTS']), store_cap=int(os.environ['CAP']), data=os.environ['DATA'])
  assert host['slots'] > 0 and host['store_cap'] > 0 and Path(host['data']).is_absolute()
  Path(host['data']).mkdir(parents=True, exist_ok=True)
  dest = home / 'nativelink'
  dest.mkdir(exist_ok=True)
  (dest / 'worker.json5').write_bytes(config.render(host, source)['worker.json5'])
  (dest / 'bootstrap-host.json').write_text(json.dumps(host, indent=2) + '\n')
  print((dest / 'worker.json5').read_text())
  PY
  ```

- [ ] Install the action sandbox and its sync units {#j12 who=claude hosts=beelink-ser,nuc11}

  The worker runs every action through `~/nativelink/action-sandbox.sh` (bubblewrap); `ci-remote-linux` sends tests to any Linux worker on the strength of it. A worker without it must never register with the hub. The script must be identical to `tools/test-sandbox/linux_remote_action_sandbox.sh` on main (it carries the `bwrap --chdir` fix of December 2026). Install the sync timer and status reporter from a main checkout, as `.buildkite/linux-agents-runbook.md`, "Automatic Linux sandbox sync and drift reporting", describes:

  ```sh
  checkout="$HOME/mono-re"; private_ip='<LAN-IPv4>'
  install -d -m 755 "$HOME/nativelink" "$HOME/.config/systemd/user"
  install -m 755 "$checkout/tools/remote-execution/nativelink/sandbox-sync.py" "$checkout/tools/remote-execution/nativelink/sandbox-status.py" "$HOME/nativelink/"
  install -m 644 "$checkout"/tools/remote-execution/nativelink/nativelink-sandbox-{sync.service,sync.timer,status.service} "$HOME/.config/systemd/user/"
  printf 'NL_SANDBOX_STATUS_BIND=%s\n' "$private_ip" > "$HOME/.config/nativelink-sandbox-status.env"
  systemctl --user daemon-reload
  systemctl --user start nativelink-sandbox-sync.service
  journalctl --user -u nativelink-sandbox-sync.service -n 20 --no-pager   # "installed main sha256=..."
  systemctl --user enable --now nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  curl --fail "http://$private_ip:9787/sandbox"
  ```

  As of 2026-12-09 the sync units are not installed on any Linux worker, so the copies are maintained by hand: the `bwrap --chdir` fix was installed on zoologist, empiricist and headcrash on 2026-12-01, and is unconfirmed on diziet. Installing the units above is the intended state.

  For the manual recovery fallback, with the sync timer stopped, install only the verified main copy and show the result:

  ```sh
  systemctl --user stop nativelink-sandbox-sync.timer
  install -m 755 "$HOME/mono-re/tools/test-sandbox/linux_remote_action_sandbox.sh" "$HOME/nativelink/action-sandbox.sh"
  sha256sum "$HOME/mono-re/tools/test-sandbox/linux_remote_action_sandbox.sh" "$HOME/nativelink/action-sandbox.sh"
  systemctl --user start nativelink-sandbox-sync.timer
  ```

  Complete J16 after recovery; identical hashes do not substitute for the behavior gate.

- [ ] Install the user unit and a memory cap {#j14 who=claude hosts=beelink-ser,nuc11}

  Copy `nativelink/headcrash-worker/nativelink-worker.service` and the `60-v1.8.conf` drop-in from `$HOME/mono-re`, then compute and write `memory.conf` using the single per-slot rule so a burst of compiles is killed inside the worker's cgroup instead of the agent or OS:

  - `MemoryHigh = 2 * slots` GiB
  - `MemoryMax = MemoryHigh + min(4, max(2, slots // 4))` GiB
  - `OOMScoreAdjust = 300`
  - RAM guard: `MemoryMax <= total_ram_gib - (3 + 2 * agents + (8 if host == 'headcrash' else 0))` (for example, `headcrash` at 16 slots on ~61 GiB with 2 agents gets `32G`/`36G`, `empiricist` at 20 slots on 57 GiB gets `40G`/`44G`, and `zoologist` and `diziet` at 3 slots on 14 GiB get `6G`/`8G`).

  `ethicsgradient` departs from the per-slot rule on purpose. At 24 slots the rule gives `48G`/`52G`, which fails the RAM guard on its ~60 GiB with 6 agents (budget 45). The repo owner decided on 2026-12-09 to raise it from 20 to 24 slots and keep the limits that were in place at 20 slots: `MemoryHigh=36G`, `MemoryMax=40G`. Measurement over about 80 minutes, including a burst with all 20 slots busy, showed whole-host RAM used p95 26 GB and max 43 GB, with the worker at its 36G soft limit but mostly reclaimable file cache, no OOM kills and negligible memory stalls. Run J14 there with `SLOTS=24 MEMORY_HIGH_GIB=36 MEMORY_MAX_GIB=40`; the RAM guard still applies to the override (40 <= 60 - (3 + 2 \* 6) = 45). Re-measure after a full day of CI at 24 slots and again after the host moves to the 10G switch, then revisit these values. On 2026-12-11 the repo owner raised Buildkite to `spawn=6` in `/etc/buildkite-agent/buildkite-agent.cfg` and its agent cgroup to `MemoryHigh=28G`, `MemoryMax=32G` in `/etc/systemd/system/buildkite-agent.service.d/50-coordinator.conf`; `Nice=10`, `CPUWeight=20`, and `IOWeight=20` are unchanged. The former four-agent cgroup thrashed at 16G/20G during a local-fallback build (17.5 GB RAM, 33.8 GB swap, about 96% memory pressure), and all agents lost their Buildkite heartbeats. The host has 60 GB, with the remainder available to the NativeLink worker; the worker limits above are unchanged.

  During onboarding, this reads `slots` from `~/nativelink/bootstrap-host.json` written in J13. When changing slots later (N2), pass `SLOTS=<new-slots>` before the command.

  ```sh
  W="$HOME/mono-re/tools/remote-execution/nativelink/headcrash-worker"
  install -d -m 755 "$HOME/.config/systemd/user/nativelink-worker.service.d"
  install -m 644 "$W/nativelink-worker.service" "$HOME/.config/systemd/user/"
  install -m 644 "$W/nativelink-worker.service.d/60-v1.8.conf" "$HOME/.config/systemd/user/nativelink-worker.service.d/"
  python3 - <<'PY'
  import json, os, re, socket
  from pathlib import Path
  home = Path.home()
  slots = int(os.environ['SLOTS']) if os.environ.get('SLOTS') else int(json.loads((home / 'nativelink/bootstrap-host.json').read_text())['slots'])
  assert slots > 0, slots
  mem_kb = int(re.search(r'^MemTotal:\s+(\d+)\s+kB$', Path('/proc/meminfo').read_text(), re.M).group(1))
  ram_gib = mem_kb // (1024 * 1024)
  cfg = Path('/etc/buildkite-agent/buildkite-agent.cfg')
  spawn_match = re.search(r'^spawn=(\d+)$', cfg.read_text(), re.M) if cfg.exists() and os.access(cfg, os.R_OK) else None
  agents = int(os.environ['AGENTS']) if os.environ.get('AGENTS') else (int(spawn_match.group(1)) if spawn_match else 2)
  host = socket.gethostname().split('.', 1)[0]
  reserve = 3 + 2 * agents + (8 if host == 'headcrash' else 0)
  budget = ram_gib - reserve
  high = 2 * slots
  hard = high + min(4, max(2, slots // 4))
  # Measured per-host departure from the per-slot rule (see the ethicsgradient note above).
  if os.environ.get('MEMORY_HIGH_GIB') or os.environ.get('MEMORY_MAX_GIB'):
      assert os.environ.get('MEMORY_HIGH_GIB') and os.environ.get('MEMORY_MAX_GIB'), 'Set both MEMORY_HIGH_GIB and MEMORY_MAX_GIB, or neither'
      high, hard = int(os.environ['MEMORY_HIGH_GIB']), int(os.environ['MEMORY_MAX_GIB'])
      assert 0 < high < hard, (high, hard)
  assert hard <= budget, f'MemoryMax={hard}G exceeds RAM budget {budget}G (ram={ram_gib}G, reserve={reserve}G, slots={slots}, agents={agents})'
  conf = home / '.config/systemd/user/nativelink-worker.service.d/memory.conf'
  conf.write_text(f'[Service]\nMemoryHigh={high}G\nMemoryMax={hard}G\nOOMScoreAdjust=300\n')
  print(f'{host}: slots={slots} ram={ram_gib}G reserve={reserve}G -> MemoryHigh={high}G MemoryMax={hard}G')
  PY
  systemctl --user daemon-reload
  ```

  ```sh
  systemctl --user show nativelink-worker -p MemoryHigh -p MemoryMax -p OOMScoreAdjust
  systemctl --user cat nativelink-worker
  ```

- [ ] Add the host to every Linux agent's sandbox map, then start the worker {#j15 who=laptop hosts=beelink-ser,nuc11}

  **No Linux agent hook exports `CI_LINUX_SANDBOX_STATUS_URLS` today** (as of 2026-12-09). Until the fleet-wide gate is enabled per `.buildkite/linux-agents-runbook.md`, the script below is a safe no-op that prints `Sandbox map is unset` and exits 0; it never silently enables a partial map. Once any Linux agent exports the map, this adds the new worker without dropping existing entries.

  J12's reporter must answer before running this step. From the laptop, open `ssh -t <agent-host>` on **each** Linux agent, including the new one; existing hosts need their sudo password after L3. In each session, run this with the new worker's LAN address:

  ```sh
  HOST='<host>' URL='http://<private-ip>:9787/sandbox' sudo --preserve-env=HOST,URL python3 - <<'PY'
  import json, os, shlex, urllib.request
  from pathlib import Path
  host, url = os.environ['HOST'], os.environ['URL']
  with urllib.request.urlopen(url, timeout=10) as response: status = json.load(response)
  assert status['host'] == host and status['executable'], status
  p = Path('/etc/buildkite-agent/hooks/environment')
  lines = p.read_text().splitlines()
  values, kept = {}, []
  for line in lines:
      plain = line.strip().removeprefix('export ').strip()
      if plain.startswith('CI_LINUX_SANDBOX_STATUS_URLS='):
          values.update(json.loads(shlex.split(plain.split('=', 1)[1])[0]))
      elif not line.lstrip('# ').startswith(('export CI_LINUX_SANDBOX_STATUS_URLS=', 'CI_LINUX_SANDBOX_STATUS_URLS=')):
          kept.append(line)
  if not values:
      print('Sandbox map is unset; retain existing gate state until the full fleet is ready')
      raise SystemExit(0)
  values[host] = url
  setting = 'export CI_LINUX_SANDBOX_STATUS_URLS=' + shlex.quote(json.dumps(values, sort_keys=True))
  p.write_text('\n'.join(kept + [setting]) + '\n')
  print(setting)
  PY
  ```

  Then on the new worker, as `bduff`:

  ```sh
  systemctl --user enable --now nativelink-worker.service
  (
    deadline=$((SECONDS + 60))
    until invocation="$(systemctl --user show -p InvocationID --value nativelink-worker.service)" &&
      [ -n "$invocation" ] &&
      journalctl --user _SYSTEMD_INVOCATION_ID="$invocation" --no-pager | grep 'Worker registered with scheduler'; do
      if [ "$SECONDS" -ge "$deadline" ]; then
        echo 'nativelink-worker.service did not register with the scheduler within 60 seconds (lines from this start only)' >&2
        exit 1
      fi
      sleep 2
    done
  )
  ```

- [ ] Gate: run the per-worker sandbox gate {#j16 who=laptop hosts=beelink-ser,nuc11}

  From the laptop, run the gate using D9's Linux main checkout and D7's Bazel on the new host. Run as `buildkite-agent`, whose SSD paths and GitHub credentials are ready. This preserves `OSFamily=linux` and adds the worker selector; it never disables Bazel caches.

  ```sh
  ssh -t <host> 'sudo -u buildkite-agent -H bash -c '\''cd /var/lib/buildkite-agent/mono-gate && bazel --bazelrc=.ci.bazelrc test --config=ci-linux --config=ci-remote-linux --remote_executor=grpc://rbe.local:50051 --remote_cache=grpc://rbe.local:50051 --remote_default_exec_properties=worker-host=<host> //tools/test-sandbox/...'\'''
  ```

  D9 prepares this separate agent-owned checkout because Ubuntu may deny traversal of bduff's home. Expect the sandbox guards and network opt-in tests to pass. Read the execution summary: remote execution is live evidence; a cached result remains valid but does not prove a new execution. J12's sandbox self-test and J15's reporter/registration checks remain required. Do not bypass a cache to manufacture evidence.

- [ ] Install and verify the active fleet release worker binary (Azure Spot) {#j20 who=laptop hosts=azure-spot}

  Spot workers are excluded from the static `hosts` list in `release/hosts.json`, so install the exact active approved fleet release (`<build>-<40-hex-commit>` from `~/nativelink-macos-hub/release-latest-approved.json` on `headcrash`) onto the persistent OS disk, verify the outer `.sha256` and every manifest entry with `bundle.py unpack`, confirm `~/nativelink/nativelink --version` prints the version that release was built from (never install `hub/nativelink` as a worker), cross-check its SHA-256 against an active Linux fleet peer (`empiricist`), and record `~/nativelink/release-state.json`.

  The expected version is read from the fork pin in `nativelink/build-worker.sh` **at the approved release's own mono commit**, so it follows pin bumps without an edit here. The step stops if that pin does not contain the Spot routing commit (`466e6c9d54ef`): the first Spot install has to wait for a release that does.

  ```sh
  # Laptop: read the active approved fleet release and peer worker checksum, then transfer and verify
  APPROVED_VER=$(ssh headcrash 'jq -er .version ~/nativelink-macos-hub/release-latest-approved.json')
  PEER_SHA=$(ssh empiricist 'sha256sum ~/nativelink/nativelink | awk "{print \$1}"')
  echo "Approved fleet release: $APPROVED_VER (peer worker sha256: $PEER_SHA)"
  # Derive the expected version from the pin that release was built from
  RAW='Accept: application/vnd.github.raw'
  PIN=$(gh api -H "$RAW" "repos/spinyfin/mono/contents/tools/remote-execution/nativelink/build-worker.sh?ref=${APPROVED_VER##*-}" | grep -E '^(NATIVELINK_VERSION|NATIVELINK_COMMIT|reported_version)=')
  EXPECTED_VERSION=$(bash -euc "$PIN"'; echo "nativelink $reported_version"') || exit 1
  PIN_COMMIT=$(bash -euc "$PIN"'; echo "$NATIVELINK_COMMIT"') || exit 1
  SPOT_COMMIT=466e6c9d54ef509e215096850c05ef3233b975b8
  case "$(gh api "repos/spinyfin/nativelink/compare/$SPOT_COMMIT...$PIN_COMMIT" --jq .status)" in
    ahead|identical) echo "Expecting: $EXPECTED_VERSION" ;;
    *) echo "Release pin $PIN_COMMIT does not contain Spot routing commit $SPOT_COMMIT"; exit 1 ;;
  esac
  # Place nativelink-artifacts/$APPROVED_VER/linux-x86_64.tar.gz and .sha256 in ~/Downloads/nativelink-release/
  ssh <host> "mkdir -p ~/nativelink-download ~/nativelink/releases"
  scp ~/Downloads/nativelink-release/linux-x86_64.tar.gz ~/Downloads/nativelink-release/linux-x86_64.tar.gz.sha256 <host>:nativelink-download/
  ssh <host> "APPROVED_VER='$APPROVED_VER' PEER_SHA='$PEER_SHA' EXPECTED_VERSION='$EXPECTED_VERSION' python3 - <<'PY'
  import hashlib, json, os, shutil, subprocess
  from pathlib import Path
  home = Path.home()
  dl = home / 'nativelink-download'
  ver = os.environ['APPROVED_VER']
  peer_sha = os.environ['PEER_SHA']
  expected_archive_sha = (dl / 'linux-x86_64.tar.gz.sha256').read_text().split()[0]
  dest = home / 'nativelink/releases' / ver
  subprocess.run(['python3', str(home / 'mono-re/tools/remote-execution/nativelink/release/bundle.py'), 'unpack', str(dl / 'linux-x86_64.tar.gz'), expected_archive_sha, str(dest)], check=True)
  manifest = json.loads((dest / 'manifest.json').read_text())
  assert manifest['version'] == ver and manifest['platform'] == 'linux-x86_64', manifest
  worker_bin = dest / 'nativelink'
  sha = hashlib.sha256(worker_bin.read_bytes()).hexdigest()
  assert sha == peer_sha, f'Worker binary sha256 {sha} does not match active Linux peer {peer_sha}'
  target = home / 'nativelink/nativelink'
  tmp = home / 'nativelink/.nativelink.tmp'
  shutil.copy2(worker_bin, tmp)
  os.chmod(tmp, 0o755)
  os.replace(tmp, target)
  out = subprocess.check_output([str(target), '--version'], text=True).strip()
  assert out == os.environ['EXPECTED_VERSION'], f'Unexpected worker version: {out!r}'
  (home / 'nativelink/release-state.json').write_text(json.dumps({'version': ver, 'release': str(dest), 'binary_sha256': sha, 'nativelink_version': out}, indent=2) + '\n')
  print('FLEET_BINARY_OK', ver, out, sha)
  PY"
  ```

- [ ] Verify unique worker identity and render persistent `worker.json5` (Azure Spot) {#j21 who=claude hosts=azure-spot}

  Confirm `<host>` has a unique `^[a-z]+$` short hostname, does not collide with `release/hosts.json` or any sibling Spot VM (`/etc/machine-id`, SSH host key, and Tailscale IPv4 must all differ when bringing up `balveda` alongside `horza`), and render `/home/bduff/nativelink/worker.json5` on the persistent OS disk using `E8`'s verified private `NL_SPOT_HUB_HOST`, the slot count from this host's `ephemeral_hosts` entry in `release/hosts.json` (currently 8), `remote_cache_compression=True`, `DATA=/mnt/ephemeral/nativelink-linux-worker/v1.8`, and the conservative non-reflink `ext4` cap `CAP=257698037760` (`240 GiB`). Because `FilesystemStore` `<content_path>.exec` `0o555` copies are uncounted by `max_bytes` and allocate full blocks on non-reflink `ext4` (up to `2 * max_bytes`), the proposed `450 GiB` (`483183820800` B) CAS figure is **provisional** and is refused by default on `ext4` unless `ALLOW_PROVISIONAL_CAS_CAP=1` is explicitly passed after verifying `content.exec / content` headroom or CoW reflink sharing (F11, `mono#5371`). Keep `nativelink-worker.service` stopped and disabled here.

  The rendered file must also carry `worker_tier=spot` and no `local_only`. That comes from the reviewed renderer (A15), which the block selects with `tier='spot'`, never from a hand edit. Before writing anything, the block runs the routing attestation's own worker-config check (J24) on the rendered bytes. A wrong label, including `local_only`, exits non-zero without writing `worker.json5` or printing `SPOT_WORKER_CONFIG_OK`. A `~/mono-re` older than the Spot-aware renderer is refused this way, while a stale `release/hosts.json` checkout would silently render the previous slot count; the command below pulls `~/mono-re` first and prints the commit before rendering. Changing slots on an existing Spot host requires pulling `~/mono-re`, re-running J21, restarting `nativelink-worker.service`, and requalifying (J24–J27). To lower the count for one session without a release, see the end of J23.

  ```sh
  git -C ~/mono-re pull --ff-only
  git -C ~/mono-re rev-parse --short HEAD
  HOST='<host>' CAP='257698037760' DATA='/mnt/ephemeral/nativelink-linux-worker/v1.8' PEER_IDENTITY_JSON='' python3 - <<'PY'
  import json, os, re, socket, subprocess, sys
  from pathlib import Path
  home = Path(os.environ.get('NL_TEST_HOME', str(Path.home())))
  source = Path(os.environ.get('NL_REPO_NATIVELINK', str(home / 'mono-re/tools/remote-execution/nativelink')))
  sys.path[:0] = [str(source / 'release'), str(source)]
  import config
  import spot_routing_attestation
  name = os.environ['HOST'].strip()
  static_host = os.environ.get('NL_TEST_HOSTNAME') or socket.gethostname().split('.', 1)[0]
  assert re.fullmatch(r'[a-z]+', name), f'Spot worker name {name!r} must match ^[a-z]+$'
  assert static_host == name, f'Runtime hostname {static_host!r} does not match {name!r}'
  inventory = config.inventory(source / 'release/hosts.json')
  fleet = {h['name'] for h in inventory['hosts']}
  assert name not in fleet, f'{name!r} collides with release/hosts.json'
  approved = next((h for h in inventory.get('ephemeral_hosts', []) if h['name'] == name), None)
  assert approved and approved['platform'] == 'linux-x86_64' and approved['tier'] == 'spot', f'{name!r} needs an approved Linux Spot entry in release/hosts.json'
  slots = approved.get('slots')
  assert type(slots) is int and slots > 0, f'{name!r} needs a positive slot count in release/hosts.json'
  dest = home / 'nativelink'
  env_lines = dict(
      line.split('=', 1)
      for line in (dest / 'hub-endpoint.env').read_text().splitlines()
      if '=' in line and not line.startswith('#')
  )
  hub_host = env_lines['NL_SPOT_HUB_HOST'].strip()
  assert hub_host and not hub_host.endswith('.local') and hub_host != '127.0.0.1', f'Invalid private hub_host: {hub_host!r}'
  my_identity = {
      'name': name,
      'machine_id': Path(os.environ.get('NL_TEST_MACHINE_ID', '/etc/machine-id')).read_text().strip(),
      'ssh_host_key': Path(os.environ.get('NL_TEST_SSH_PUB', '/etc/ssh/ssh_host_ed25519_key.pub')).read_text().split()[1],
      'tailscale_ip': (os.environ.get('NL_TEST_TAILSCALE_IP') or subprocess.check_output(['tailscale', 'ip', '-4'], text=True).splitlines()[0]).strip(),
  }
  if os.environ.get('PEER_IDENTITY_JSON'):
      peer = json.loads(Path(os.environ['PEER_IDENTITY_JSON']).read_text())
      for field in ('name', 'machine_id', 'ssh_host_key', 'tailscale_ip'):
          assert my_identity[field] != peer[field], f'Cloned VM collision with peer on {field}: {my_identity[field]!r}'
  SAFE_EXT4_MAX_BYTES = 257_698_037_760    # 240 GiB: 2*240 + 36 GiB work/tmp = 516 GiB <= ~860 GiB ext4
  PROVISIONAL_MAX_BYTES = 483_183_820_800  # 450 GiB provisional ceiling
  cap = int(os.environ['CAP'])
  assert 100_000_000_000 <= cap <= PROVISIONAL_MAX_BYTES, cap
  if cap > SAFE_EXT4_MAX_BYTES and os.environ.get('ALLOW_PROVISIONAL_CAS_CAP') != '1':
      raise RuntimeError(
          f'CAP={cap} exceeds conservative non-reflink ext4 cap {SAFE_EXT4_MAX_BYTES} (240 GiB): '
          'NativeLink <content_path>.exec copies are uncounted by max_bytes (up to 2*max_bytes on ext4) '
          'and can exhaust the temporary disk near the provisional 450 GiB target. '
          'Keep CAP=257698037760 until content.exec ratio or CoW reflink sharing is verified, '
          'then set ALLOW_PROVISIONAL_CAS_CAP=1 if raising within budget'
      )
  host = dict(
      name=name,
      platform='linux-x86_64',
      user='bduff',
      home=str(home),
      hub_host=hub_host,
      tier='spot',
      remote_cache_compression=True,
      slots=slots,
      store_cap=cap,
      data=os.environ['DATA'],
  )
  rendered = config.render(host, source)['worker.json5']
  spot_routing_attestation.validate_worker_config(rendered, name)
  (dest / 'worker.json5').write_bytes(rendered)
  (dest / 'bootstrap-host.json').write_text(json.dumps(host, indent=2) + '\n')
  (dest / 'spot-identity.json').write_text(json.dumps(my_identity, indent=2) + '\n')
  print('SPOT_WORKER_CONFIG_OK', name, hub_host, slots, cap)
  PY
  ```

  When onboarding `balveda`, first merge its approved 32-slot `ephemeral_hosts` entry and deploy the hub as required by A15; J21 refuses an unlisted host. Then copy `horza:nativelink/spot-identity.json` to `/tmp/peer-spot-identity.json` on `balveda` and pass `PEER_IDENTITY_JSON=/tmp/peer-spot-identity.json` so a cloned OS image is caught immediately.

- [ ] Install the isolated action sandbox, sync timer, and Tailscale-bound status reporter (Azure Spot) {#j22 who=claude hosts=azure-spot}

  Install `sandbox-sync.py`, `sandbox-status.py`, and the three user units onto the persistent OS disk, binding port 9787 strictly to `tailscale0`'s IPv4 (`100.x.y.z`, never `0.0.0.0` or the Azure VNet address). Run `nativelink-sandbox-sync.service` once and require its build- and test-mode `bubblewrap` self-test to pass before enabling the timer and reporter.

  ```sh
  checkout="$HOME/mono-re"
  ts_ip="$(tailscale ip -4 | head -n1)"
  python3 -c "import ipaddress,sys; assert ipaddress.ip_address(sys.argv[1]) in ipaddress.ip_network('100.64.0.0/10')" "$ts_ip"
  install -d -m 755 "$HOME/nativelink" "$HOME/.config/systemd/user" "$HOME/.config"
  install -m 755 "$checkout/tools/remote-execution/nativelink/sandbox-sync.py" "$checkout/tools/remote-execution/nativelink/sandbox-status.py" "$HOME/nativelink/"
  install -m 644 "$checkout"/tools/remote-execution/nativelink/nativelink-sandbox-{sync.service,sync.timer,status.service} "$HOME/.config/systemd/user/"
  printf 'NL_SANDBOX_STATUS_BIND=%s\n' "$ts_ip" > "$HOME/.config/nativelink-sandbox-status.env"
  systemctl --user daemon-reload
  systemctl --user start nativelink-sandbox-sync.service
  journalctl --user -u nativelink-sandbox-sync.service -n 20 --no-pager
  test -x "$HOME/nativelink/action-sandbox.sh"
  systemctl --user enable --now nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  (
    deadline=$((SECONDS + 15))
    until curl --fail --silent --show-error --noproxy '*' --max-time 2 "http://$ts_ip:9787/sandbox"; do
      if [ "$SECONDS" -ge "$deadline" ]; then
        echo "J22: the sandbox status reporter did not answer http://$ts_ip:9787/sandbox within 15 seconds" >&2
        exit 1
      fi
      sleep 1
    done
  )
  ```

- [ ] Install the worker user unit, `112G`/`120G` memory cap, and fail-closed ephemeral launcher (keep disabled) (Azure Spot) {#j23 who=claude hosts=azure-spot}

  The 32-slot limit matches the VM's 32 physical cores: on `Standard_D16ads_v5`, 16 slots on 8 physical cores made tests 2.6 times slower, while 8 slots ran at local speed. The memory budget is `MemoryHigh=112G`, `MemoryMax=120G` of 128 GiB: the VM runs nothing but this worker, so it gets everything except a few GiB for the OS. With 8 tests the old VM peaked at about 34 GB, so 32 tests may come close to the limit; `MemoryHigh` slows and reclaims the worker 8 GiB before `MemoryMax` kills. If `memory.events` in the worker's cgroup shows `high` climbing steadily or any `oom_kill`, lower the slot count for the session as below. The RAM guard still refuses a machine too small for this budget.

  Install `nativelink-worker.service` (which sets `SuccessExitStatus=143` so a normal `SIGTERM` stop leaves the unit `inactive` rather than `failed`, while `Restart=always` and `RestartPreventExitStatus=78` still apply), `60-v1.8.conf`, `memory.conf` (fixed budget on 128 GiB RAM with no Buildkite agents: `MemoryHigh=112G`, `MemoryMax=120G`, `OOMScoreAdjust=300`), and `70-spot-ephemeral.conf` (ordered after `60-v1.8.conf`) plus `/home/bduff/nativelink/check-ephemeral-ready.py` on the persistent OS disk. `[Unit]` `AssertPathIsMountPoint=/mnt/ephemeral` refuses to start the unit at all when unmounted, and `check-ephemeral-ready.py --exec` runs as the main `ExecStart` process before `os.execv`ing `nativelink`: if `/mnt/ephemeral` shares `st_dev` with `/`, `.ready` or `v1.8/{content,tmp,work}` is missing/unwritable, or `action-sandbox.sh` is missing/non-executable, the main process exits `78` so `RestartPreventExitStatus=78` stops `Restart=always` fail-closed without crash-looping (`RestartPreventExitStatus=` applies only to `ExecStart=`, not `ExecStartPre=`). Keep `nativelink-worker.service` **disabled and stopped** until J24 verifies test-only routing.

  ```sh
  W="$HOME/mono-re/tools/remote-execution/nativelink/headcrash-worker"
  install -d -m 755 "$HOME/nativelink" "$HOME/.config/systemd/user/nativelink-worker.service.d"
  install -m 644 "$W/nativelink-worker.service" "$HOME/.config/systemd/user/"
  install -m 644 "$W/nativelink-worker.service.d/60-v1.8.conf" "$HOME/.config/systemd/user/nativelink-worker.service.d/"
  cat > "$HOME/nativelink/check-ephemeral-ready.py" <<'PY'
  #!/usr/bin/env python3
  """Fail closed (exit 78) unless the disposable SSD mount and sandbox are ready."""
  import argparse, os, sys
  from pathlib import Path

  EX_CONFIG = 78

  def check(root=Path("/"), mountpoint=Path("/mnt/ephemeral"), home=None):
      home = Path(home) if home is not None else Path.home()
      if not mountpoint.is_dir():
          raise RuntimeError(f"missing mountpoint: {mountpoint}")
      root_dev = os.stat(root).st_dev
      mp_dev = os.stat(mountpoint).st_dev
      if mp_dev == root_dev:
          raise RuntimeError(f"{mountpoint} is not a separate mounted filesystem (shares st_dev with {root})")
      ready = mountpoint / "nativelink-linux-worker/.ready"
      if not ready.is_file() or ready.is_symlink() or os.stat(ready).st_dev != mp_dev:
          raise RuntimeError(f"missing or unverified ephemeral readiness marker: {ready}")
      store = mountpoint / "nativelink-linux-worker/v1.8"
      for sub in (store, store / "content", store / "tmp", store / "work"):
          if not sub.is_dir() or sub.is_symlink() or os.stat(sub).st_dev != mp_dev:
              raise RuntimeError(f"missing store directory on ephemeral filesystem: {sub}")
          if not os.access(sub, os.W_OK | os.X_OK):
              raise RuntimeError(f"store directory is not writable: {sub}")
      sandbox = home / "nativelink/action-sandbox.sh"
      if not sandbox.is_file() or sandbox.is_symlink() or not os.access(sandbox, os.X_OK):
          raise RuntimeError(f"missing or non-executable action sandbox: {sandbox}")

  def main(argv=None):
      ap = argparse.ArgumentParser()
      ap.add_argument("--exec", dest="exec_argv", nargs=argparse.REMAINDER)
      args = ap.parse_args(argv)
      home = Path(os.environ.get("NL_CHECK_HOME") or Path.home())
      check(
          root=Path(os.environ.get("NL_CHECK_ROOT", "/")),
          mountpoint=Path(os.environ.get("NL_CHECK_MOUNTPOINT", "/mnt/ephemeral")),
          home=home,
      )
      if args.exec_argv:
          import subprocess
          admission = home / "nativelink/check-spot-admission.py"
          if not admission.is_file() or not os.access(admission, os.X_OK):
              raise RuntimeError(f"missing executable {admission}; complete J24 before starting worker")
          rc = subprocess.run([sys.executable, str(admission)], check=False).returncode
          if rc != 0:
              raise RuntimeError(f"test-only routing admission check failed (exit {rc})")
          os.execv(args.exec_argv[0], args.exec_argv)
      return 0

  if __name__ == "__main__":
      try:
          raise SystemExit(main())
      except Exception as exc:
          print(f"check-ephemeral-ready: REFUSED: {exc}", file=sys.stderr)
          raise SystemExit(EX_CONFIG)
  PY
  chmod 0755 "$HOME/nativelink/check-ephemeral-ready.py"
  cat > "$HOME/.config/systemd/user/nativelink-worker.service.d/70-spot-ephemeral.conf" <<'EOF'
  [Unit]
  AssertPathIsMountPoint=/mnt/ephemeral
  AssertFileNotEmpty=/mnt/ephemeral/nativelink-linux-worker/.ready

  [Service]
  ExecStart=
  ExecStart=/usr/bin/python3 %h/nativelink/check-ephemeral-ready.py --exec %h/nativelink/nativelink %h/nativelink/worker.json5
  RestartPreventExitStatus=78
  EOF
  python3 - <<'PY'
  import re
  from pathlib import Path
  mem_kb = int(re.search(r'^MemTotal:\s+(\d+)\s+kB$', Path('/proc/meminfo').read_text(), re.M).group(1))
  ram_gib = mem_kb // (1024 * 1024)
  budget = ram_gib - 3  # OS reserve; Spot workers run no Buildkite agents.
  high, hard = 112, 120  # Independent of CPU slots on the dedicated 128 GiB VM.
  assert hard <= budget, f'MemoryMax={hard}G exceeds RAM budget {budget}G'
  conf = Path.home() / '.config/systemd/user/nativelink-worker.service.d/memory.conf'
  conf.write_text(f'[Service]\nMemoryHigh={high}G\nMemoryMax={hard}G\nOOMScoreAdjust=300\n')
  print(f'MemoryHigh={high}G MemoryMax={hard}G (budget={budget}G)')
  PY
  systemctl --user daemon-reload
  systemctl --user disable --now nativelink-worker.service 2>/dev/null || true
  "$HOME/nativelink/check-ephemeral-ready.py" && echo EPHEMERAL_PRECHECK_OK
  test "$(systemctl --user show -p UnitFileState --value nativelink-worker.service)" = disabled &&
    test "$(systemctl --user show -p ActiveState --value nativelink-worker.service)" = inactive ||
    { echo 'J23: nativelink-worker.service must be installed, disabled and inactive:' >&2
      systemctl --user show -p UnitFileState,ActiveState nativelink-worker.service >&2; false; }
  ```

  **Lower the slot count for one session.** Change only the worker's `cpu_count` value and leave `max_inflight_tasks` at 32. Every action reserves at least one `cpu_count` at the hub, so the hub then runs at most that many tests at once, with no release, no hub change and no `Slot drift`. Drain and stop the worker first (the L7 block with `RESUME=0`), then run this from the laptop with the count you want:

  ```sh
  ssh <host> 'python3 - 24' <<'PY'
  import re, sys
  from pathlib import Path
  slots = int(sys.argv[1])
  assert 1 <= slots <= 32, f'slots must be 1-32, got {slots}'
  path = Path.home() / 'nativelink/worker.json5'
  text, count = re.subn(r'(cpu_count: \{ values: \[")\d+("\] \})', rf'\g<1>{slots}\g<2>', path.read_text())
  assert count == 1, f'expected one cpu_count value, found {count}'
  path.write_text(text)
  print(f'cpu_count={slots}')
  PY
  ```

  The routing attestation covers the exact bytes of `worker.json5`, so run both J24 blocks again (the second one starts the worker), then `~/.config/ci-runbook/spot-requalify.sh <host>`. To go back to 32, repeat the same steps with `32`; re-running J21 also restores it.

- [ ] Gate: verify test-only routing prerequisite before enabling the worker (Azure Spot) {#j24 who=laptop hosts=azure-spot}

  **Hard admission gate.** The worker may start only when its own config and a routing attestation both show that the hub's `spot_spillover` policy will confine it to Linux tests. Anything missing, stale or different exits `78` and leaves `nativelink-worker.service` stopped and disabled. The same check runs on every later service start (J23).

  **What must be true**

  - `worker.json5` has exactly `worker_tier: ["spot"]`, `OSFamily: ["linux"]` and `worker-host: ["<host>"]`, and no `local_only`. These are exact matches; prefixes never count.
  - The hub's `MAIN_SCHEDULER` has a `spot_spillover` setting in which:

  | Setting                 | Required value                                                                                               |
  | ----------------------- | ------------------------------------------------------------------------------------------------------------ |
  | `enabled`               | `true` or `false`; the config default. J26 changes the live switch, and a hub restart returns to this value. |
  | `spot_hosts`            | contains exactly `<host>` as an entry                                                                        |
  | `quarantined_hosts`     | a subset of `spot_hosts`; may be empty                                                                       |
  | `quarantine_on_connect` | `true`, so no Spot worker takes ordinary tests before it is probed                                           |
  - The hub matches `OSFamily`, `local_only`, `worker_tier` and `worker-host` as `exact`, and every connected static worker registers `worker_tier=local`, `local_only=1` and a `worker-host` that is not in `spot_hosts`.

  **The routing attestation.** Run `tools/remote-execution/nativelink/spot_routing_attestation.py` on `headcrash`, from a clean checkout of `main` (it needs the loopback admin endpoint and the deployed hub files). It is read-only: it never turns spillover on, never releases quarantine, and accepts no override flags. Do not write the attestation by hand, and do not edit or skip the check. The command's contract:

  - _Inputs:_ `--host <host>`; `--worker-config <path>`, a byte-for-byte copy of `<host>`'s `~/nativelink/worker.json5`; `--hub-config` and `--hub-env`, the deployed `~/nativelink-macos-hub/hub.json5` and `hub.env`; and `--hub-binary`, the running hub executable. It reads the admin address from `hub.env` and fetches `/admin/scheduler/MAIN_SCHEDULER/workers` itself.
  - _Checks:_ every condition above, with environment references in the hub config resolved, that the running hub loaded this exact config and binary, and that if `<host>` is already connected it is quarantined.
  - _Output:_ on success, one JSON object on stdout with the fields below, and exit `0`. On any failure, an error on stderr, **nothing** on stdout, and a non-zero exit. Install the output unmodified as `<host>:~/nativelink/test-only-routing.json`.

  ```sh
  # Run on the laptop. headcrash's clean main checkout is ~/mono-re.
  (
    set -euo pipefail
    host='<host>'
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    # J24 must prove the hub's deployed identity configuration, not just the
    # reviewed checkout: an unlisted worker is reported as unexpected and blocks
    # every worker rollout. Match one whole CSV entry, since a later approved
    # Spot host may share the rendered line. Report SSH or read failures
    # separately from a missing entry, and clear any stale attestation on
    # <host> so the on-VM admission check also stops the step.
    if ssh headcrash "grep -Eq '^NL_HEALTH_EPHEMERAL_WORKERS=([^,]*,)*${host}(,.*)?$' \"\$HOME/nativelink-macos-hub/hub.env\""; then
      echo "HUB_EPHEMERAL_IDENTITY_OK $host"
    else
      rc=$?
      ssh "$host" 'rm -f ~/nativelink/test-only-routing.json' || true
      if [ "$rc" -eq 1 ]; then
        echo "J24 blocked: $host is missing from NL_HEALTH_EPHEMERAL_WORKERS in the hub deployed hub.env; merge its hosts.json ephemeral_hosts entry and approve nativelink-hub-deploy first" >&2
      else
        echo "J24 blocked: failed to read hub.env on headcrash (ssh/grep exit $rc)" >&2
      fi
      exit "$rc"
    fi
    scp "$host:nativelink/worker.json5" "$tmp/worker.json5"
    scp "$tmp/worker.json5" "headcrash:/tmp/$host-worker.json5"
    # A stale checkout runs an older producer, which admission then rejects.
    ssh headcrash 'git -C ~/mono-re pull --ff-only'
    ssh headcrash "python3 \"\$HOME/mono-re/tools/remote-execution/nativelink/spot_routing_attestation.py\" \
      --host $host \
      --worker-config /tmp/$host-worker.json5 \
      --hub-config \"\$HOME/nativelink-macos-hub/hub.json5\" \
      --hub-env \"\$HOME/nativelink-macos-hub/hub.env\" \
      --hub-binary \"\$HOME/nativelink-macos-hub/nativelink\"" \
      > "$tmp/test-only-routing.json"
    # set -e prevents installing partial output if ssh or the producer fails.
    scp "$tmp/test-only-routing.json" "$host:nativelink/test-only-routing.json"
  )
  ```

  | Field                  | Value                                                                                                         |
  | ---------------------- | ------------------------------------------------------------------------------------------------------------- |
  | `schema`               | `nativelink-spot-routing/v1`                                                                                  |
  | `mono_commit`          | 40-hex mono commit the command ran from                                                                       |
  | `producer_sha256`      | SHA-256 of the command's own file; must match the copy in `<host>`'s `~/mono-re`                              |
  | `host`                 | exact `worker-host` being admitted                                                                            |
  | `scheduler`            | `MAIN_SCHEDULER`                                                                                              |
  | `worker_api_uri`       | the `worker_api_endpoint` URI in `worker.json5`                                                               |
  | `worker_config_sha256` | SHA-256 of the exact `worker.json5` bytes                                                                     |
  | `hub_config_sha256`    | SHA-256 of the deployed `hub.json5` bytes                                                                     |
  | `hub_version`          | the running hub's `--version` output; must equal the worker's (J20), since hub and workers upgrade together   |
  | `property_types`       | object giving the hub's match type for `OSFamily`, `local_only`, `worker_tier` and `worker-host`              |
  | `spot_spillover`       | object with the four resolved settings in the table above                                                     |
  | `static_workers`       | non-empty list with `worker-host`, `worker_tier` and `local_only` for every connected worker that is not Spot |

  Produce a new attestation after re-rendering `worker.json5`, after J20, and after every hub rollout. Pull `~/mono-re` on `<host>` to the attesting commit first.

  Before running the check, confirm that every A15 prerequisite is deployed and that E9 passed. Leave `CI_LINUX_SANDBOX_STATUS_URLS` on production Linux Buildkite agents untouched: a preemptible host in that fail-closed list would fail every production Linux CI step whenever Azure evicts the VM.

  Then, on `<host>` as `bduff`:

  ```sh
  cat > "$HOME/nativelink/check-spot-admission.py" <<'PY'
  #!/usr/bin/env python3
  """Refuse (exit 78) to start an Azure Spot worker that is not confined to Linux tests."""
  import hashlib, json, os, re, sys
  from pathlib import Path

  EX_CONFIG = 78
  PRODUCER = "mono-re/tools/remote-execution/nativelink/spot_routing_attestation.py"
  EXACT_KEYS = ("OSFamily", "local_only", "worker_tier", "worker-host")

  def _parse_json5(text):
      stripped = re.sub(
          r'"(?:\\.|[^"\\])*"|(//[^\n]*)',
          lambda m: "" if m.group(1) else m.group(0),
          text,
      )
      quoted = re.sub(
          r'"(?:\\.|[^"\\])*"|([\{,]\s*)([a-zA-Z_][a-zA-Z_0-9]*)(\s*:)',
          lambda m: f'{m.group(1)}"{m.group(2)}"{m.group(3)}' if m.group(2) else m.group(0),
          stripped,
      )
      return json.loads(
          re.sub(
              r'"(?:\\.|[^"\\])*"|,\s*([}\]])',
              lambda m: m.group(1) if m.group(1) else m.group(0),
              quoted,
          )
      )

  def need(ok, message):
      if not ok:
          raise RuntimeError(message)

  def sha256(path):
      return hashlib.sha256(Path(path).read_bytes()).hexdigest()

  def check_worker(cfg, host):
      need(re.fullmatch(r"[a-z]+", host), f"invalid Spot hostname {host!r}; expected ^[a-z]+$ until mono#5401 is deployed")
      workers = cfg.get("workers") or []
      need(len(workers) == 1 and "local" in workers[0], "expected exactly one local worker entry in worker.json5")
      local = workers[0]["local"]
      need(local.get("name") == f"{host}-", f"worker name prefix {local.get('name')!r} must be '{host}-'")
      need(local.get("entrypoint", "").endswith("/nativelink/action-sandbox.sh"), "worker entrypoint is not action-sandbox.sh")
      uri = (local.get("worker_api_endpoint") or {}).get("uri", "")
      need(uri.startswith(("grpc://", "grpcs://")) and ".local:" not in uri and "127.0.0.1" not in uri,
           f"worker_api_endpoint {uri!r} must use the private non-LAN hub endpoint")
      props = local.get("platform_properties") or {}
      for key, want in (("worker-host", host), ("OSFamily", "linux"), ("worker_tier", "spot")):
          got = (props.get(key) or {}).get("values")
          need(got == [want], f"{key} property {got!r} must equal [{want!r}]; the worker would not be confined to Linux tests")
      need("local_only" not in props, "a Spot worker must not declare local_only")
      return uri

  def check_attestation(att, host, uri, worker_config, producer, version):
      for key, want in (
          ("schema", "nativelink-spot-routing/v1"),
          ("host", host),
          ("scheduler", "MAIN_SCHEDULER"),
          ("worker_api_uri", uri),
          ("worker_config_sha256", sha256(worker_config)),
          ("producer_sha256", sha256(producer)),
          ("hub_version", version),
          ("property_types", {key: "exact" for key in EXACT_KEYS}),
      ):
          need(att.get(key) == want, f"routing attestation {key} is {att.get(key)!r}, expected {want!r}; produce a new attestation")
      need(re.fullmatch(r"[0-9a-f]{40}", str(att.get("mono_commit"))), "routing attestation has no 40-hex mono_commit")
      need(re.fullmatch(r"[0-9a-f]{64}", str(att.get("hub_config_sha256"))), "routing attestation has no hub_config_sha256")
      spot = att.get("spot_spillover") or {}
      hosts, held = spot.get("spot_hosts"), spot.get("quarantined_hosts")
      need(isinstance(spot.get("enabled"), bool), "spot_spillover.enabled is not recorded")
      need(isinstance(hosts, list) and host in hosts, f"{host!r} is not an exact entry in spot_hosts {hosts!r}")
      need(isinstance(held, list) and set(held) <= set(hosts), "quarantined_hosts must be a subset of spot_hosts")
      need(spot.get("quarantine_on_connect") is True, "quarantine_on_connect must be true")
      static = att.get("static_workers")
      need(isinstance(static, list) and static, "routing attestation lists no static workers")
      for row in static:
          name = row.get("worker-host")
          need(name and name not in hosts and row.get("worker_tier") == "local" and row.get("local_only") == "1",
               f"static worker {row!r} is not marked worker_tier=local, local_only=1 with its own worker-host")

  def check_upload(record):
      need(record.get("received_mbps", 0) >= record.get("required_mbps", 0) >= 155, "sustained upload gate (E9) has not passed")

  def verify(home, host):
      base = home / "nativelink"
      uri = check_worker(_parse_json5((base / "worker.json5").read_text()), host)
      check_upload(json.loads((base / "upload-gate.json").read_text()))
      need((home / PRODUCER).is_file(), "routing attestation producer is missing from ~/mono-re; pull that checkout to the attesting commit before admission")
      need((base / "test-only-routing.json").is_file(), "missing routing attestation; Spot admission stays blocked")
      check_attestation(
          json.loads((base / "test-only-routing.json").read_text()), host, uri, base / "worker.json5",
          home / PRODUCER, json.loads((base / "release-state.json").read_text())["nativelink_version"])

  if __name__ == "__main__":
      home = Path(os.environ.get("NL_CHECK_HOME", str(Path.home())))
      host = os.environ.get("NL_CHECK_HOST", "<host>")
      try:
          verify(home, host)
      except Exception as exc:
          print(f"check-spot-admission: BLOCKED: {exc}", file=sys.stderr)
          raise SystemExit(EX_CONFIG)
      print(f"SPOT_TEST_ONLY_ADMISSION_OK host={host}")
  PY
  chmod 0755 "$HOME/nativelink/check-spot-admission.py"
  "$HOME/nativelink/check-spot-admission.py" || exit 1
  systemctl --user enable --now nativelink-worker.service
  (
    deadline=$((SECONDS + 60))
    until invocation="$(systemctl --user show -p InvocationID --value nativelink-worker.service)" &&
      [ -n "$invocation" ] &&
      journalctl --user _SYSTEMD_INVOCATION_ID="$invocation" --no-pager | grep 'Worker registered with scheduler'; do
      if [ "$SECONDS" -ge "$deadline" ]; then
        echo 'nativelink-worker.service did not register with the scheduler within 60 seconds (lines from this start only)' >&2
        exit 1
      fi
      sleep 2
    done
  )
  ```

  The worker is now connected and quarantined. It receives nothing until J26, and only the pinned probe until J27.

- [ ] Turn on Spot spillover at the hub (Azure Spot) {#j26 who=laptop hosts=azure-spot}

  Do this **before** the probe: while spillover is off, the hub sends a Spot worker nothing, so a pinned probe would wait and then fail. The host stays quarantined, so turning spillover on does not yet give it ordinary tests. The switch covers every Spot host.

  This installs two laptop helpers in `~/.config/ci-runbook/` that J25, J27, L7–L9 and N9 reuse. `spot-admin.py` runs on `headcrash` over SSH and talks to the loopback admin endpoint. `spot-requalify.sh` probes a quarantined host and releases it only if the probe passed and the same worker connection is still there.

  ```sh
  mkdir -p ~/.config/ci-runbook
  cat > ~/.config/ci-runbook/spot-admin.py <<'PY'
  """Usage on headcrash: python3 - {enable|disable|quarantined|quarantine|release} HOST [WORKER_ID]"""
  import json, os, sys, urllib.request
  action, host = sys.argv[1], sys.argv[2]
  with open(os.path.expanduser('~/nativelink-macos-hub/hub.env')) as f:
      env = dict(line.strip().split('=', 1) for line in f if '=' in line and not line.startswith('#'))
  base = f"http://{env['NL_HUB_ADMIN_LISTEN']}/admin/scheduler/MAIN_SCHEDULER"
  opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

  def post(path):
      opener.open(urllib.request.Request(base + path, data=b'', method='POST'), timeout=10).read()

  def quarantined_worker():
      with opener.open(base + '/workers', timeout=10) as r:
          rows = json.load(r)
      found = [w for w in rows if (w.get('platform_properties') or {}).get('worker-host') == host]
      if len(found) != 1:
          sys.exit(f'Expected 1 registered worker for {host}, got {len(found)}')
      props = found[0]['platform_properties']
      if props.get('worker_tier') != 'spot' or props.get('OSFamily') != 'linux' or 'local_only' in props:
          sys.exit(f'{host} is not registered as a Linux Spot worker: {props}')
      # The hub omits is_quarantined when it is false.
      return found[0]['id'], found[0].get('is_quarantined', False)

  if action == 'disable':
      post('/set_spot_spillover/0')
      print('SPOT_SPILLOVER_OFF')
  elif action == 'quarantine':
      post(f'/set_spot_quarantine/{host}/1')
      print('SPOT_QUARANTINED', host)
  elif action in ('enable', 'quarantined', 'release'):
      wid, held = quarantined_worker()
      if not held:
          sys.exit(f'{host} is not quarantined; refusing to {action}')
      if action == 'enable':
          post('/set_spot_spillover/1')
          print('SPOT_SPILLOVER_ON')
      elif action == 'quarantined':
          print(wid)
      else:
          if len(sys.argv) != 4 or sys.argv[3] != wid:
              sys.exit(f'{host} reconnected as {wid} since the probe; probe it again')
          post(f'/set_spot_quarantine/{host}/0')
          now, held = quarantined_worker()
          if now != wid or held:
              post(f'/set_spot_quarantine/{host}/1')
              sys.exit(f'{host} changed during release; quarantined again')
          print('SPOT_QUARANTINE_RELEASED', wid)
  else:
      sys.exit(__doc__)
  PY
  cat > ~/.config/ci-runbook/spot-requalify.sh <<'SH'
  #!/usr/bin/env bash
  # Probe a quarantined Spot host with pinned tests, then release that same worker.
  set -euo pipefail
  host=${1:?usage: spot-requalify.sh HOST}
  dir=$(cd "$(dirname "$0")" && pwd)
  admin() { ssh headcrash "python3 - $*" < "$dir/spot-admin.py"; }
  wid=$(admin quarantined "$host")
  # Require the marker as well as exit 0: a truncated probe script would exit 0 too.
  ssh "$host" 'nativelink/spot-probe.sh probe' < /dev/null | grep '^SPOT_PROBE_OK '
  admin release "$host" "$wid"
  SH
  chmod 0755 ~/.config/ci-runbook/spot-requalify.sh
  ssh headcrash 'python3 - enable <host>' < ~/.config/ci-runbook/spot-admin.py
  ```

  **Off switch.** To take all Spot workers out of use at once, without touching the VMs:

  ```sh
  ssh headcrash 'python3 - disable <host>' < ~/.config/ci-runbook/spot-admin.py
  ```

  The live switch is not saved. A hub restart returns to `spot_spillover.enabled` from the deployed config, so repeat this step after a hub restart unless that default is `true`. Make a lasting change through the reviewed hub config, never by editing `hub.env` on `headcrash`.

- [ ] Gate: probe the quarantined worker with pinned Linux tests, and show that a compile is refused (Azure Spot) {#j25 who=laptop hosts=azure-spot}

  Only after J24 and J26. Spillover must already be enabled by a person (J26) and the target host must still be quarantined (`spot-admin.py quarantined <host>` below verifies quarantine); the probe never enables spillover or releases quarantine. The probe is the sandbox test suite, pinned to the exact `worker-host=<host>`. Compiles can never run on this worker, so the probe builds the tests on the gate client itself (`--spawn_strategy=local`, on the VM but outside NativeLink) and sends only the test runs to the hub. A fresh `NL_SPOT_PROBE_ID` makes each run new to the caches, which stay on. The script checks Bazel's own record that every test executed remotely instead of coming from a cache.

  The second mode sends a pinned Rust compile and requires the hub to refuse it. The compile stays queued until `unsatisfiable_action_timeout_s` (5 minutes) and then fails with `Action cannot be scheduled`. The wait is bounded (`NL_SPOT_REFUSAL_TIMEOUT_S`, default `420` seconds, allowed range `1..900`) so the negative check cannot hang. Any other outcome, including success, timeout, or a different error, fails the gate.

  Install the script on `<host>` as `bduff`:

  ```sh
  cat > "$HOME/nativelink/spot-probe.sh" <<'SH'
  #!/usr/bin/env bash
  # Usage: spot-probe.sh {probe|refuse-compile}
  set -euo pipefail
  mode=${1:?probe or refuse-compile}
  host=${NL_CHECK_HOST:-<host>}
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
  SH
  chmod 0755 "$HOME/nativelink/spot-probe.sh"
  ```

  Then, from the laptop, run both checks against one unbroken worker connection. Comparing the worker ID before and after rules out a compile that was "refused" only because the worker had gone:

  ```sh
  set -euo pipefail
  WID=$(ssh headcrash 'python3 - quarantined <host>' < ~/.config/ci-runbook/spot-admin.py)
  ssh <host> 'nativelink/spot-probe.sh probe && nativelink/spot-probe.sh refuse-compile' < /dev/null
  test "$(ssh headcrash 'python3 - quarantined <host>' < ~/.config/ci-runbook/spot-admin.py)" = "$WID"
  ssh <host> 'journalctl --user -u nativelink-worker --since -30m --no-pager | grep -cE "executable-variant copy failed|ByteStream|bwrap:" || true; du -sh /mnt/ephemeral/nativelink-linux-worker/v1.8/*'
  ```

  Require `SPOT_PROBE_OK`, `SPOT_COMPILE_REFUSED_OK`, a journal count of zero, and populated `content` under `/mnt/ephemeral/nativelink-linux-worker/v1.8`. Leave the host quarantined if anything fails; once every check passes, release it using J27 (`~/.config/ci-runbook/spot-requalify.sh <host>` and its post-release compile check).

- [ ] Release the probed worker from quarantine (Azure Spot) {#j27 who=laptop hosts=azure-spot}

  This lets the worker take ordinary Linux tests once local workers are full. The helper probes again and releases only the worker connection it just probed. The compile check then runs once more, because quarantine is no longer what keeps other work off the host. If that check fails, the host goes straight back into quarantine.

  ```sh
  set -euo pipefail
  ~/.config/ci-runbook/spot-requalify.sh <host>
  if ! ssh <host> 'nativelink/spot-probe.sh refuse-compile' < /dev/null; then
    ssh headcrash 'python3 - quarantine <host>' < ~/.config/ci-runbook/spot-admin.py
    exit 1
  fi
  ```

  Require `SPOT_QUARANTINE_RELEASED` and `SPOT_COMPILE_REFUSED_OK`. Every reconnect puts the host back in quarantine, so run `spot-requalify.sh <host>` again after each one (L7, L8, L9, N9).

## K. Monitoring

Every step here binds to the Tailscale address: check `tailscale ip -4` prints a `100.x` address first. Run without one, exporters listen on every interface (that happened on gravitas). Prometheus and Grafana configuration is published by Buildkite from the repository; never hand-edit `/etc/prometheus/prometheus.yml` or copy dashboards on headcrash.

| Port  | What                          | macOS                                                                         | Linux                                                         |
| ----- | ----------------------------- | ----------------------------------------------------------------------------- | ------------------------------------------------------------- |
| 45876 | Beszel agent                  | `dev.dubh.beszel-agent` LaunchAgent                                           | `beszel-agent.service` (system)                               |
| 9100  | node_exporter                 | `com.brianduff.node_exporter` LaunchAgent                                     | `prometheus-node-exporter.service` + `tailscale.conf` drop-in |
| 9111  | volume probe                  | `com.brianduff.nativelink-volume`                                             | n/a                                                           |
| 9112  | fseventsd monitor             | `com.brianduff.fseventsd-monitor` (+ root `com.brianduff.fseventsd-watchdog`) | n/a                                                           |
| 9787  | sandbox status reporter (LAN) | n/a                                                                           | `nativelink-sandbox-status.service` (user)                    |

### macOS

- [ ] Install the Beszel agent {#k1 who=claude hosts=mac}

  Copy the LaunchAgent from a fleet Mac (it holds the hub's public key and disk settings), then set this host's listen address:

  ```sh
  # Laptop
  ssh anaplian 'cat ~/Library/LaunchAgents/dev.dubh.beszel-agent.plist' | ssh <host> 'cat > ~/Library/LaunchAgents/dev.dubh.beszel-agent.plist'
  # On <host>
  mkdir -p /opt/homebrew/var/lib/beszel-agent /opt/homebrew/var/log
  plutil -lint ~/Library/LaunchAgents/dev.dubh.beszel-agent.plist
  ```

  The next block sets `EXTRA_FILESYSTEMS` before loading the agent so Beszel charts the build disks.

  Before loading the plist, set its filesystem list from the mounted disks (an empty value is correct when there are no external build filesystems). Re-run this block after storage changes:

  ```sh
  python3 - <<'PY'
  from pathlib import Path
  import os, plistlib, subprocess
  p = Path.home() / 'Library/LaunchAgents/dev.dubh.beszel-agent.plist'
  job = plistlib.loads(p.read_bytes())
  env = job.setdefault('EnvironmentVariables', {})
  address = subprocess.check_output(['tailscale', 'ip', '-4'], text=True).strip()
  assert address.startswith('100.') and '\n' not in address
  env['LISTEN'] = address + ':45876'
  env['EXTRA_FILESYSTEMS'] = ','.join(path + '__' + Path(path).name for path in ('/Volumes/ssd', '/Volumes/build-storage') if os.path.ismount(path))
  p.write_bytes(plistlib.dumps(job))
  print(env['LISTEN'], env['EXTRA_FILESYSTEMS'])
  PY
  plutil -lint ~/Library/LaunchAgents/dev.dubh.beszel-agent.plist
  launchctl bootout gui/$(id -u)/dev.dubh.beszel-agent 2>/dev/null || true
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.dubh.beszel-agent.plist
  launchctl print gui/$(id -u)/dev.dubh.beszel-agent | grep -E 'state =|pid ='
  ```

- [ ] Add the host to Beszel {#k2 who=browser hosts=mac}

  [zakalwe.taildbc1e.ts.net](https://zakalwe.taildbc1e.ts.net) › Add System, Name `<host>`, Host `<host>`, Port 45876.

- [ ] Install node_exporter {#k3 who=claude hosts=mac}

  With the repo's idempotent script. It installs a `KeepAlive` LaunchAgent that binds the Tailscale address and retries every 10 s until Tailscale is up (Homebrew's own service stays down after a restart), and removes `sh.brew.node_exporter`. Never `brew services start node_exporter` as well.

  ```sh
  git -C ~/mono-re pull -q
  bash ~/mono-re/tools/remote-execution/node_exporter/setup-macos.sh
  launchctl print "gui/$(id -u)/com.brianduff.node_exporter" | grep -E 'state =|pid ='
  curl -s --max-time 5 "http://$(tailscale ip -4):9100/metrics" | grep -c '^node_'
  ```

- [ ] Install the fseventsd monitor and watchdog {#k4 who=claude hosts=mac}

  `fseventsd` on a busy worker can grow past the host's memory (19 GB on rascal, 10 GB on arbitrary, 2026-11-30). One `sudo` run installs the root watchdog LaunchDaemon (restarts `fseventsd` above 512 MiB, clears at 384 MiB) and the user exporter on 9112, and verifies `fseventsd_watchdog_up 1`. Run without `sudo` it installs only the exporter, which is what gravitas and killingtime have today.

  ```sh
  /usr/bin/python3 ~/mono-re/tools/remote-execution/fseventsd/install-fseventsd-monitor.py --print-plan
  sudo /usr/bin/python3 ~/mono-re/tools/remote-execution/fseventsd/install-fseventsd-monitor.py
  /usr/bin/python3 ~/mono-re/tools/remote-execution/fseventsd/install-fseventsd-monitor.py --check
  grep -qxF 'export CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1' /opt/homebrew/etc/buildkite-agent/hooks/environment || printf '\nexport CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1\n' >> /opt/homebrew/etc/buildkite-agent/hooks/environment
  ```

- [ ] Install the volume probe and its Buildkite hooks {#k5 who=claude hosts=mac}

  After I4 and J3 (it reads the worker's data directory from its plist and the cache paths from `.ci.bazelrc`). It installs a probe on 9111 that checks those paths every ten seconds, and `pre-checkout`/`pre-command` hooks that refuse a job when a path has stalled or the probe is unreachable. Pass every agent repository's `.ci.bazelrc`; rerun whenever those paths or `NL_WORKER_DATA` change.

  ```sh
  test -f ~/mono-re/.ci.bazelrc || { echo "Missing root .ci.bazelrc in D5 checkout"; exit 1; }
  /usr/bin/python3 ~/mono-re/tools/remote-execution/nativelink/install-volume-probe.py \
    --worker-plist ~/Library/LaunchAgents/com.brianduff.nativelink.plist \
    --bazelrc ~/mono-re/.ci.bazelrc --listen-address "$(tailscale ip -4)"
  curl --max-time 8 -fsS -X POST http://127.0.0.1:9111/check; echo
  ```

  D5's cone-mode sparse checkout includes top-level files, including `.ci.bazelrc`; the check above verifies it before installing hooks. For another agent repository, pass its `.ci.bazelrc` with another `--bazelrc` argument. If jobs on the host fail at once with a volume message, read `~/Library/Logs/nativelink-volume/probe.log` and the README section "Mac worker volume stalls".

- [ ] Add the host to the release inventory {#j8 who=laptop hosts=mac}

  After the worker gate and exporters are healthy, prepare the inventory and Prometheus changes in **one** PR. Do not publish the inventory alone: validation requires matching monitoring entries. Run from the laptop main checkout, using the bootstrap record saved on the host by J3:

  ```sh
  scp <host>:nativelink/bootstrap-host.json /tmp/ci-bootstrap-host.json
  REPO='<absolute-mono-checkout>' python3 - <<'PY'
  import json, os
  from pathlib import Path
  root = Path(os.environ['REPO'])
  path = root / 'tools/remote-execution/nativelink/release/hosts.json'
  doc = json.loads(path.read_text())
  host = json.loads(Path('/tmp/ci-bootstrap-host.json').read_text())
  matches = [i for i, entry in enumerate(doc['hosts']) if entry['name'] == host['name']]
  assert len(matches) <= 1
  if matches:
      assert doc['hosts'][matches[0]] == host, 'Already inventoried with different values: use N2'
  else:
      doc['hosts'].append(host)
      path.write_text(json.dumps(doc, indent=2) + '\n')
  print(json.dumps(host, indent=2))
  PY
  ```

  Check the effective server forwarding policy in an interactive SSH session on the new host. Defaults normally allow it; only if forwarding is disabled, install the following per-user rule, using `brianduff`:

  ```sh
  LOGIN='brianduff'
  sudo /usr/sbin/sshd -T -C "user=$LOGIN,host=<host>,addr=<laptop-LAN-IP>" | grep -E '^(allowtcpforwarding|permitlisten) '
  ```

  If needed, this repeatable override permits the two loopback listeners for the worker login:

  ```sh
  LOGIN='brianduff'
  printf 'Match User %s\n  AllowTcpForwarding yes\n  PermitListen 127.0.0.1:19781 127.0.0.1:19782\nMatch all\n' "$LOGIN" | sudo tee /etc/ssh/sshd_config.d/00-nativelink-forward.conf
  sudo /usr/sbin/sshd -t || exit 1
  sudo /usr/sbin/sshd -T -C "user=$LOGIN,host=<host>,addr=<laptop-LAN-IP>" | grep -E '^(allowtcpforwarding|permitlisten) '
  ```

  Remote Login starts sshd for new connections, so reconnect for the new policy. Confirm the effective output allows both listeners; an earlier overriding rule must be resolved before deployment. J18 authorizes the deploy key and updates `NATIVELINK_DEPLOY_KNOWN_HOSTS`. Finish J18 and K6 before publishing this PR.

- [ ] Authorize the deploy key and pin the host keys {#j18 who=claude hosts=mac}

  From the laptop, authorize the existing deploy public key on this host (the public half of `NATIVELINK_DEPLOY_SSH_KEY` from the credential store; never generate a replacement). Then rebuild `NATIVELINK_DEPLOY_KNOWN_HOSTS` from each inventoried host's own `/etc/ssh/ssh_host_ed25519_key.pub` over the already-trusted B3 SSH session, including this host. Cross-check fingerprints, validate every entry with strict host-key checking and the deploy private key, upload with `bk api`, and confirm `updated_at` changed. Stop if any key cannot be verified. Do not use `ssh-keyscan` as the trust root. Every inventoried host must answer SSH.

  ```sh
  # Laptop
  set -euo pipefail
  HOST='<host>'
  REPO='<absolute-mono-checkout>'
  DEPLOY_PUB='<absolute-deploy-public-key-file>'
  DEPLOY_KEY='<absolute-deploy-private-key-file>'
  DEPLOY_USER='brianduff'
  WORKDIR=$(mktemp -d)
  trap 'rm -rf "$WORKDIR"' EXIT
  umask 077
  ssh-copy-id -i "$DEPLOY_PUB" "$HOST"
  ssh "$HOST" 'ssh-keygen -lf ~/.ssh/authorized_keys'
  HOST="$HOST" REPO="$REPO" DEPLOY_USER="$DEPLOY_USER" WORKDIR="$WORKDIR" python3 - <<'PY'
  import json, os, subprocess, sys
  from pathlib import Path
  host = os.environ['HOST']
  work = Path(os.environ['WORKDIR'])
  repo = Path(os.environ['REPO'])
  default_user = os.environ['DEPLOY_USER']
  doc = json.loads((repo / 'tools/remote-execution/nativelink/release/hosts.json').read_text())
  users = {entry['name']: entry['user'] for entry in doc['hosts']}
  names = list(users)
  if host not in users:
      names.append(host)
      users[host] = default_user
  failed = []
  lines = []
  for name in names:
      pub = subprocess.run(['ssh', name, 'cat /etc/ssh/ssh_host_ed25519_key.pub'], capture_output=True, text=True)
      if pub.returncode != 0 or not pub.stdout.strip():
          failed.append(name)
          print('UNVERIFIED', name, 'cannot read /etc/ssh/ssh_host_ed25519_key.pub', file=sys.stderr)
          continue
      parts = pub.stdout.split()
      if len(parts) < 2 or parts[0] != 'ssh-ed25519':
          failed.append(name)
          print('UNVERIFIED', name, 'expected ssh-ed25519 host key', file=sys.stderr)
          continue
      tmp = work / (name + '.pub')
      tmp.write_text(pub.stdout if pub.stdout.endswith('\n') else pub.stdout + '\n')
      remote = subprocess.run(['ssh', name, 'ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub'], capture_output=True, text=True)
      local = subprocess.run(['ssh-keygen', '-lf', str(tmp)], capture_output=True, text=True)
      if remote.returncode != 0 or local.returncode != 0 or remote.stdout.split()[1:2] != local.stdout.split()[1:2]:
          failed.append(name)
          print('UNVERIFIED', name, 'fingerprint mismatch', remote.stdout.strip(), local.stdout.strip(), file=sys.stderr)
          continue
      print(name, local.stdout.split()[1], users[name])
      lines.append(name + ',' + name + '.local ' + parts[0] + ' ' + parts[1])
  if failed:
      sys.exit('stop: unverified host keys: ' + ', '.join(failed))
  (work / 'users.json').write_text(json.dumps(users))
  (work / 'known_hosts').write_text('\n'.join(lines) + '\n')
  PY
  USERS_JSON="$WORKDIR/users.json" KNOWN_HOSTS="$WORKDIR/known_hosts" DEPLOY_KEY="$DEPLOY_KEY" python3 - <<'PY'
  import json, os, subprocess, sys
  from pathlib import Path
  users = json.loads(Path(os.environ['USERS_JSON']).read_text())
  known = os.environ['KNOWN_HOSTS']
  key = os.environ['DEPLOY_KEY']
  failed = []
  for name, user in users.items():
      cmd = ['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
             '-o', 'StrictHostKeyChecking=yes', '-o', 'IdentitiesOnly=yes',
             '-o', 'GlobalKnownHostsFile=/dev/null', '-o', 'UserKnownHostsFile=' + known,
             '-o', 'IdentityFile=' + key, '-o', 'User=' + user, name, 'hostname']
      result = subprocess.run(cmd, capture_output=True, text=True)
      if result.returncode != 0:
          failed.append(name)
          print('UNVERIFIED', name, result.stderr.strip(), file=sys.stderr)
          continue
      print('STRICT_OK', name, result.stdout.strip())
  if failed:
      sys.exit('stop: strict host-key checking failed: ' + ', '.join(failed))
  PY
  CLUSTER=$(bk api /clusters | jq -er '.[] | select(.name=="Default cluster") | .id')
  SECRET=$(bk api "/clusters/${CLUSTER}/secrets" | jq -er '.[] | select(.key=="NATIVELINK_DEPLOY_KNOWN_HOSTS") | .id')
  test -n "$CLUSTER" && test -n "$SECRET"
  BEFORE=$(bk api "/clusters/${CLUSTER}/secrets/${SECRET}" | jq -er '.updated_at')
  PAYLOAD=$(python3 -c 'import json,pathlib,sys; print(json.dumps({"value": pathlib.Path(sys.argv[1]).read_text()}))' "$WORKDIR/known_hosts")
  bk api -X PUT "/clusters/${CLUSTER}/secrets/${SECRET}/value" -d "$PAYLOAD" >/dev/null
  AFTER=$(bk api "/clusters/${CLUSTER}/secrets/${SECRET}" | jq -er '.updated_at')
  echo "updated_at $BEFORE -> $AFTER"
  test "$AFTER" != "$BEFORE"
  ```

- [ ] Add the host to Prometheus {#k6 who=laptop hosts=mac}

  After the exporters are responding, update the same laptop checkout as the inventory step. Set the Tailscale IPv4 printed by E; for headcrash's existing hub node exporter retain `127.0.0.1`. This edits only this host's static entries, preserving other hosts and comments. Run it twice to confirm the second diff is unchanged.

  ```sh
  REPO='<absolute-mono-checkout>' HOST='<host>' IP='<Tailscale-IPv4>' PLATFORM='macos' python3 - <<'PY'
  import ipaddress, json, os, re, sys
  from pathlib import Path
  root = Path(os.environ['REPO'])
  host, address, platform = (os.environ[k] for k in ('HOST', 'IP', 'PLATFORM'))
  assert re.fullmatch(r'[a-z][a-z0-9-]*', host) and platform in ('macos', 'linux')
  ipaddress.IPv4Address(address)
  directory = root / 'tools/remote-execution/prometheus'
  sys.path.insert(0, str(directory))
  import validate
  path = directory / 'prometheus.yml'
  text = path.read_text()
  jobs = [('node', 9100)] + ([('nativelink-volume', 9111), ('fseventsd', 9112)] if platform == 'macos' else [])
  for job, port in jobs:
      start = re.search(r'(?m)^  - job_name: ' + re.escape(job) + r'\s*$', text)
      assert start, job
      next_job = re.search(r'(?m)^  - job_name:', text[start.end():])
      stop = start.end() + next_job.start() if next_job else len(text)
      block = text[start.start():stop]
      # Each static entry begins at six spaces; leave comments and unrelated entries intact.
      pattern = re.compile(r'(?m)^      - targets:.*\n(?:        [^\n]*\n)*')
      def keep(match):
          entry = validate.parse_yaml('static_configs:\n' + match[0])['static_configs'][0]
          return '' if entry.get('labels', {}).get('instance') == host else match[0]
      block = pattern.sub(keep, block)
      labels = dict(instance=host)
      if job == 'node': labels.update(platform=platform, pool=platform, worker_id=host)
      target = ('127.0.0.1' if host == 'headcrash' and job == 'node' else address) + ':' + str(port)
      entry = '      - targets: [' + json.dumps(target) + ']\n        labels: { ' + ', '.join(k + ': ' + v for k, v in labels.items()) + ' }\n'
      # Insert immediately after static_configs so trailing comments keep their meaning.
      assert block.count('    static_configs:\n') == 1
      block = block.replace('    static_configs:\n', '    static_configs:\n' + entry, 1)
      text = text[:start.start()] + block + text[stop:]
      print(job, target, labels)
  validate.parse_yaml(text)
  path.write_text(text)
  PY
  bazel test //tools/remote-execution:release_test //tools/remote-execution/prometheus:prometheus_test
  ```

  Publish the combined inventory/monitoring PR after validation. After merge, Buildkite publishes Prometheus; never copy this YAML directly to the hub.

- [ ] Tell the hub to expect this worker {#j9 who=laptop hosts=mac}

  On headcrash as the existing hub service owner, use the **total** desired worker count after the inventory PR merges. Reapplying the total is safe; adding one each time is not. Do not restart the hub.

  ```sh
  COUNT='<total-inventoried-workers>' python3 - <<'PY'
  import os, re
  from pathlib import Path
  count = int(os.environ['COUNT'])
  assert count > 0
  p = Path.home() / 'nativelink-macos-hub/hub.env'
  lines = [line for line in p.read_text().splitlines() if not re.match(r'\s*#?\s*(export\s+)?NL_HEALTH_EXPECTED_WORKERS=', line)]
  setting = f'NL_HEALTH_EXPECTED_WORKERS={count}'
  p.write_text('\n'.join(lines + [setting]) + '\n')
  print(setting)
  PY
  export XDG_RUNTIME_DIR=/run/user/$(id -u)
  systemctl --user restart nativelink-worker-slots-exporter.service
  set -a; . ~/nativelink-macos-hub/hub.env; set +a
  ~/nativelink-macos-hub/hub-health.sh --journal-unit nativelink-macos-hub.service
  ```

- [ ] Confirm the targets are up {#k7 who=claude hosts=mac}

  Query Prometheus on headcrash for this host's Tailscale address; `node`, `nativelink-volume` and `fseventsd` must all show `up`. The host also appears on the NativeLink Workers and Mac fseventsd dashboards in Grafana (`http://headcrash:3000`).

  ```sh
  IP=$(ssh <host> 'tailscale ip -4 | head -n1')
  ssh headcrash "curl -s 'http://127.0.0.1:9090/api/v1/targets?state=active'" | jq -r '.data.activeTargets[] | [.labels.job, .scrapeUrl, .health] | @tsv' | grep -F "$IP"
  ```

### Linux

- [ ] Install the Beszel agent {#k8 who=claude hosts=beelink-ser,nuc11}

  Copy the binary and its three units from an existing Linux host (they carry the hub's public key and the daily self-update timer), then set this host's listen address. The extra filesystem is added only when `/mnt/ssd` is mounted (after F6), so run this step after F6 on a host that gets a second disk. Older hosts name the device instead of the mount point (`sda1__ssd`).

  ```sh
  # Laptop
  ssh -n empiricist 'tar -C / -cf - opt/beszel-agent/beszel-agent etc/systemd/system/beszel-agent.service etc/systemd/system/beszel-agent-update.service etc/systemd/system/beszel-agent-update.timer' | ssh <host> 'sudo tar -C / -xf - --no-same-owner'
  # On <host>
  id beszel >/dev/null 2>&1 || sudo useradd --system --home-dir /nonexistent --shell /bin/false beszel
  sudo chown -R beszel:beszel /opt/beszel-agent
  sudo mkdir -p /etc/systemd/system/beszel-agent.service.d
  {
    printf '[Unit]\nAfter=tailscaled.service\n\n[Service]\nEnvironment="LISTEN=%s:45876"\n' "$(tailscale ip -4 | head -n1)"
    if mountpoint -q /mnt/ssd; then printf 'Environment="EXTRA_FILESYSTEMS=/mnt/ssd__ssd"\n'; fi
  } | sudo tee /etc/systemd/system/beszel-agent.service.d/override.conf
  sudo systemctl daemon-reload && sudo systemctl enable --now beszel-agent beszel-agent-update.timer
  ```

  ```sh
  systemctl is-active beszel-agent beszel-agent-update.timer
  sudo systemctl show beszel-agent -p Environment
  ```

- [ ] Add the host to Beszel {#k9 who=browser hosts=beelink-ser,nuc11}

  [zakalwe.taildbc1e.ts.net](https://zakalwe.taildbc1e.ts.net) › Add System, Name `<host>`, Host `<host>`, Port 45876.

- [ ] Install node_exporter {#k10 who=claude hosts=beelink-ser,nuc11}

  As a system unit bound to the Tailscale address, with a drop-in that waits for Tailscale and keeps retrying:

  ```sh
  if systemctl --user cat node-exporter.service >/dev/null 2>&1; then
    systemctl --user disable --now node-exporter.service
  fi
  sudo bash "$HOME/mono-re/tools/remote-execution/node_exporter/setup-ubuntu.sh" --mode worker
  ADDR=$(tailscale ip -4 | head -n1)
  curl -fsS --retry 15 --retry-connrefused --retry-delay 1 -o /tmp/node-exporter.metrics "http://$ADDR:9100/metrics" || { echo 'node_exporter did not answer after 15 retries'; exit 1; }
  head -n 5 /tmp/node-exporter.metrics
  ```

  (The older Linux workers still run a user unit `node-exporter.service` on 9100; disable it before running the script on them, as `prometheus/README.md` describes.)

- [ ] Add the host to `release/hosts.json` and raise `NL_HEALTH_EXPECTED_WORKERS` {#j17 who=laptop hosts=beelink-ser,nuc11}

  After the worker gate and exporters are healthy, prepare the inventory and Prometheus changes in **one** PR. Do not publish the inventory alone: validation requires matching monitoring entries. Run from the laptop main checkout, using the bootstrap record saved on the host by J13:

  ```sh
  scp <host>:nativelink/bootstrap-host.json /tmp/ci-bootstrap-host.json
  REPO='<absolute-mono-checkout>' python3 - <<'PY'
  import json, os
  from pathlib import Path
  root = Path(os.environ['REPO'])
  path = root / 'tools/remote-execution/nativelink/release/hosts.json'
  doc = json.loads(path.read_text())
  host = json.loads(Path('/tmp/ci-bootstrap-host.json').read_text())
  matches = [i for i, entry in enumerate(doc['hosts']) if entry['name'] == host['name']]
  assert len(matches) <= 1
  if matches:
      assert doc['hosts'][matches[0]] == host, 'Already inventoried with different values: use N2'
  else:
      doc['hosts'].append(host)
      path.write_text(json.dumps(doc, indent=2) + '\n')
  print(json.dumps(host, indent=2))
  PY
  ```

  Check the effective server forwarding policy in an interactive SSH session on the new host. Defaults normally allow it; only if forwarding is disabled, install the following per-user rule, using `bduff`:

  ```sh
  LOGIN='bduff'
  sudo /usr/sbin/sshd -T -C "user=$LOGIN,host=<host>,addr=<laptop-LAN-IP>" | grep -E '^(allowtcpforwarding|permitlisten) '
  ```

  If needed, this repeatable override permits the two loopback listeners for the worker login:

  ```sh
  LOGIN='bduff'
  printf 'Match User %s\n  AllowTcpForwarding yes\n  PermitListen 127.0.0.1:19781 127.0.0.1:19782\nMatch all\n' "$LOGIN" | sudo tee /etc/ssh/sshd_config.d/00-nativelink-forward.conf
  sudo /usr/sbin/sshd -t || exit 1
  sudo systemctl reload ssh
  sudo /usr/sbin/sshd -T -C "user=$LOGIN,host=<host>,addr=<laptop-LAN-IP>" | grep -E '^(allowtcpforwarding|permitlisten) '
  ```

  Reload applies the new policy to new connections. Confirm the effective output allows both listeners; an earlier overriding rule must be resolved before deployment. J19 authorizes the deploy key and updates `NATIVELINK_DEPLOY_KNOWN_HOSTS`. Finish J19 and K11 before publishing this PR.

  After K11 merges and publishes monitoring, run the hub-count commands shown in K11; do not increment a count blindly on a repeat run.

- [ ] Authorize the deploy key and pin the host keys {#j19 who=claude hosts=beelink-ser,nuc11}

  From the laptop, authorize the existing deploy public key on this host (the public half of `NATIVELINK_DEPLOY_SSH_KEY` from the credential store; never generate a replacement). Then rebuild `NATIVELINK_DEPLOY_KNOWN_HOSTS` from each inventoried host's own `/etc/ssh/ssh_host_ed25519_key.pub` over the already-trusted B3 SSH session, including this host. Cross-check fingerprints, validate every entry with strict host-key checking and the deploy private key, upload with `bk api`, and confirm `updated_at` changed. Stop if any key cannot be verified. Do not use `ssh-keyscan` as the trust root. Every inventoried host must answer SSH.

  ```sh
  # Laptop
  set -euo pipefail
  HOST='<host>'
  REPO='<absolute-mono-checkout>'
  DEPLOY_PUB='<absolute-deploy-public-key-file>'
  DEPLOY_KEY='<absolute-deploy-private-key-file>'
  DEPLOY_USER='bduff'
  WORKDIR=$(mktemp -d)
  trap 'rm -rf "$WORKDIR"' EXIT
  umask 077
  ssh-copy-id -i "$DEPLOY_PUB" "$HOST"
  ssh "$HOST" 'ssh-keygen -lf ~/.ssh/authorized_keys'
  HOST="$HOST" REPO="$REPO" DEPLOY_USER="$DEPLOY_USER" WORKDIR="$WORKDIR" python3 - <<'PY'
  import json, os, subprocess, sys
  from pathlib import Path
  host = os.environ['HOST']
  work = Path(os.environ['WORKDIR'])
  repo = Path(os.environ['REPO'])
  default_user = os.environ['DEPLOY_USER']
  doc = json.loads((repo / 'tools/remote-execution/nativelink/release/hosts.json').read_text())
  users = {entry['name']: entry['user'] for entry in doc['hosts']}
  names = list(users)
  if host not in users:
      names.append(host)
      users[host] = default_user
  failed = []
  lines = []
  for name in names:
      pub = subprocess.run(['ssh', name, 'cat /etc/ssh/ssh_host_ed25519_key.pub'], capture_output=True, text=True)
      if pub.returncode != 0 or not pub.stdout.strip():
          failed.append(name)
          print('UNVERIFIED', name, 'cannot read /etc/ssh/ssh_host_ed25519_key.pub', file=sys.stderr)
          continue
      parts = pub.stdout.split()
      if len(parts) < 2 or parts[0] != 'ssh-ed25519':
          failed.append(name)
          print('UNVERIFIED', name, 'expected ssh-ed25519 host key', file=sys.stderr)
          continue
      tmp = work / (name + '.pub')
      tmp.write_text(pub.stdout if pub.stdout.endswith('\n') else pub.stdout + '\n')
      remote = subprocess.run(['ssh', name, 'ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub'], capture_output=True, text=True)
      local = subprocess.run(['ssh-keygen', '-lf', str(tmp)], capture_output=True, text=True)
      if remote.returncode != 0 or local.returncode != 0 or remote.stdout.split()[1:2] != local.stdout.split()[1:2]:
          failed.append(name)
          print('UNVERIFIED', name, 'fingerprint mismatch', remote.stdout.strip(), local.stdout.strip(), file=sys.stderr)
          continue
      print(name, local.stdout.split()[1], users[name])
      lines.append(name + ',' + name + '.local ' + parts[0] + ' ' + parts[1])
  if failed:
      sys.exit('stop: unverified host keys: ' + ', '.join(failed))
  (work / 'users.json').write_text(json.dumps(users))
  (work / 'known_hosts').write_text('\n'.join(lines) + '\n')
  PY
  USERS_JSON="$WORKDIR/users.json" KNOWN_HOSTS="$WORKDIR/known_hosts" DEPLOY_KEY="$DEPLOY_KEY" python3 - <<'PY'
  import json, os, subprocess, sys
  from pathlib import Path
  users = json.loads(Path(os.environ['USERS_JSON']).read_text())
  known = os.environ['KNOWN_HOSTS']
  key = os.environ['DEPLOY_KEY']
  failed = []
  for name, user in users.items():
      cmd = ['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
             '-o', 'StrictHostKeyChecking=yes', '-o', 'IdentitiesOnly=yes',
             '-o', 'GlobalKnownHostsFile=/dev/null', '-o', 'UserKnownHostsFile=' + known,
             '-o', 'IdentityFile=' + key, '-o', 'User=' + user, name, 'hostname']
      result = subprocess.run(cmd, capture_output=True, text=True)
      if result.returncode != 0:
          failed.append(name)
          print('UNVERIFIED', name, result.stderr.strip(), file=sys.stderr)
          continue
      print('STRICT_OK', name, result.stdout.strip())
  if failed:
      sys.exit('stop: strict host-key checking failed: ' + ', '.join(failed))
  PY
  CLUSTER=$(bk api /clusters | jq -er '.[] | select(.name=="Default cluster") | .id')
  SECRET=$(bk api "/clusters/${CLUSTER}/secrets" | jq -er '.[] | select(.key=="NATIVELINK_DEPLOY_KNOWN_HOSTS") | .id')
  test -n "$CLUSTER" && test -n "$SECRET"
  BEFORE=$(bk api "/clusters/${CLUSTER}/secrets/${SECRET}" | jq -er '.updated_at')
  PAYLOAD=$(python3 -c 'import json,pathlib,sys; print(json.dumps({"value": pathlib.Path(sys.argv[1]).read_text()}))' "$WORKDIR/known_hosts")
  bk api -X PUT "/clusters/${CLUSTER}/secrets/${SECRET}/value" -d "$PAYLOAD" >/dev/null
  AFTER=$(bk api "/clusters/${CLUSTER}/secrets/${SECRET}" | jq -er '.updated_at')
  echo "updated_at $BEFORE -> $AFTER"
  test "$AFTER" != "$BEFORE"
  ```

- [ ] Add the host to Prometheus {#k11 who=laptop hosts=beelink-ser,nuc11}

  After the exporters are responding, update the same laptop checkout as the inventory step. Set the Tailscale IPv4 printed by E; for headcrash's existing hub node exporter retain `127.0.0.1`. This edits only this host's static entries, preserving other hosts and comments. Run it twice to confirm the second diff is unchanged.

  ```sh
  REPO='<absolute-mono-checkout>' HOST='<host>' IP='<Tailscale-IPv4>' PLATFORM='linux' python3 - <<'PY'
  import ipaddress, json, os, re, sys
  from pathlib import Path
  root = Path(os.environ['REPO'])
  host, address, platform = (os.environ[k] for k in ('HOST', 'IP', 'PLATFORM'))
  assert re.fullmatch(r'[a-z][a-z0-9-]*', host) and platform in ('macos', 'linux')
  ipaddress.IPv4Address(address)
  directory = root / 'tools/remote-execution/prometheus'
  sys.path.insert(0, str(directory))
  import validate
  path = directory / 'prometheus.yml'
  text = path.read_text()
  jobs = [('node', 9100)] + ([('nativelink-volume', 9111), ('fseventsd', 9112)] if platform == 'macos' else [])
  for job, port in jobs:
      start = re.search(r'(?m)^  - job_name: ' + re.escape(job) + r'\s*$', text)
      assert start, job
      next_job = re.search(r'(?m)^  - job_name:', text[start.end():])
      stop = start.end() + next_job.start() if next_job else len(text)
      block = text[start.start():stop]
      # Each static entry begins at six spaces; leave comments and unrelated entries intact.
      pattern = re.compile(r'(?m)^      - targets:.*\n(?:        [^\n]*\n)*')
      def keep(match):
          entry = validate.parse_yaml('static_configs:\n' + match[0])['static_configs'][0]
          return '' if entry.get('labels', {}).get('instance') == host else match[0]
      block = pattern.sub(keep, block)
      labels = dict(instance=host)
      if job == 'node': labels.update(platform=platform, pool=platform, worker_id=host)
      target = ('127.0.0.1' if host == 'headcrash' and job == 'node' else address) + ':' + str(port)
      entry = '      - targets: [' + json.dumps(target) + ']\n        labels: { ' + ', '.join(k + ': ' + v for k, v in labels.items()) + ' }\n'
      # Insert immediately after static_configs so trailing comments keep their meaning.
      assert block.count('    static_configs:\n') == 1
      block = block.replace('    static_configs:\n', '    static_configs:\n' + entry, 1)
      text = text[:start.start()] + block + text[stop:]
      print(job, target, labels)
  validate.parse_yaml(text)
  path.write_text(text)
  PY
  bazel test //tools/remote-execution:release_test //tools/remote-execution/prometheus:prometheus_test
  ```

  Publish the combined inventory/monitoring PR after validation. After merge, Buildkite publishes Prometheus; never copy this YAML directly to the hub.

  On headcrash as the existing hub service owner, use the **total** desired worker count after the inventory PR merges. Reapplying the total is safe; adding one each time is not. Do not restart the hub.

  ```sh
  COUNT='<total-inventoried-workers>' python3 - <<'PY'
  import os, re
  from pathlib import Path
  count = int(os.environ['COUNT'])
  assert count > 0
  p = Path.home() / 'nativelink-macos-hub/hub.env'
  lines = [line for line in p.read_text().splitlines() if not re.match(r'\s*#?\s*(export\s+)?NL_HEALTH_EXPECTED_WORKERS=', line)]
  setting = f'NL_HEALTH_EXPECTED_WORKERS={count}'
  p.write_text('\n'.join(lines + [setting]) + '\n')
  print(setting)
  PY
  export XDG_RUNTIME_DIR=/run/user/$(id -u)
  systemctl --user restart nativelink-worker-slots-exporter.service
  set -a; . ~/nativelink-macos-hub/hub.env; set +a
  ~/nativelink-macos-hub/hub-health.sh --journal-unit nativelink-macos-hub.service
  ```

- [ ] Confirm the Prometheus target is up {#k12 who=claude hosts=beelink-ser,nuc11}

  After the inventory/Prometheus PR from K11 merges and Buildkite publishes `prometheus.yml`, query Prometheus on headcrash for this host; the `node` target must show `up`. The host also appears on the NativeLink Workers dashboard in Grafana (`http://headcrash:3000`).

  ```sh
  # Laptop
  ssh headcrash "curl -fsS 'http://127.0.0.1:9090/api/v1/targets?state=active'" \
    | jq -er --arg host '<host>' '.data.activeTargets[] | select(.labels.instance == $host and .labels.job == "node") | [.labels.job, .scrapeUrl, .health] | @tsv' \
    | tee /dev/stderr \
    | grep -q $'\tup$'
  ```

- [ ] Install Tailscale-bound `node_exporter` and register the Spot scrape target (Azure Spot) {#k13 who=claude hosts=azure-spot}

  Install `prometheus-node-exporter` bound strictly to `<host>`'s Tailscale IPv4 (`setup-ubuntu.sh --mode worker`). Confirm `<host>:9100` is present in `prometheus/prometheus.yml` under `node-ephemeral`, with labels `job: node`, `instance: <host>`, `platform: linux`, `worker_id: <host>`, `pool: linux`, and `tier: spot` (add it in the same change as `release/hosts.json`'s `ephemeral_hosts` entry only if missing; the validator requires targets and labels to match `ephemeral_hosts` exactly). After Buildkite publishes the config, while the VM is running, confirm `up{job="node",instance="<host>"}` is 1 and the NativeLink Workers host panels show it. On hosts without swap, `Swap used` stays blank (it filters on `SwapTotal > 0`), while `Paging out to swap` reads zero (no swap filter). A deallocated VM is expected to have `up=0`; future host-down alerts must exclude `tier="spot"`.

  Keep Spot VMs out of the static `hosts` list, the static `node` scrape job, `NATIVELINK_DEPLOY_KNOWN_HOSTS`, and `NL_HEALTH_EXPECTED_WORKERS`. An offline VM in the required rollout fleet blocks fleet rollouts; scraping it separately does not.

  ```sh
  sudo bash "$HOME/mono-re/tools/remote-execution/node_exporter/setup-ubuntu.sh" --mode worker
  ADDR=$(tailscale ip -4 | head -n1)
  curl -fsS --noproxy '*' --retry 15 --retry-connrefused --retry-delay 1 -o /tmp/node-exporter.metrics "http://$ADDR:9100/metrics"
  grep 'mountpoint="/mnt/ephemeral"' /tmp/node-exporter.metrics | head -n 3
  sudo ss -ltnp 'sport = :9100'
  ```

## M. Signing certificate for flunge (macOS)

flunge's iOS jobs sign with `Apple Distribution: Brian Duff (6ZYE3S7J62)` from the `brianduff` login keychain (the Buildkite agents run as that user). Copy the existing identity to a new host; do not create a new certificate (Apple limits how many a team can have). It expires on **2027-02-23**; every Mac will need the replacement then. The private key travels as a password-protected `.p12`: get it from the laptop's existing export (`~/Desktop/flunge-dist.p12`, SHA-1 `E0ACF045589D85F8ADE020B771E08BBF89EB9C97`) or export it again from a fleet Mac's Keychain Access over Screen Sharing (login keychain › My Certificates › Export…). The `.p12` password is yours; never store it on a host or in a document. Check a `.p12` before use: `openssl pkcs12 -legacy -in FILE -nokeys -clcerts | openssl x509 -noout -subject -fingerprint -sha1 -enddate`.

- [ ] Copy the export and Apple's intermediate to the host {#m1 who=laptop hosts=mac}

  ```sh
  # Laptop
  ssh <host> 'umask 077; cat > ~/apple-distribution.p12' < ~/Desktop/flunge-dist.p12
  # On <host>: Apple WWDR G3 intermediate (a fresh host lacks it; codesign then fails "unable to build chain to self-signed root")
  curl -fsS https://www.apple.com/certificateauthority/AppleWWDRCAG3.cer -o ~/AppleWWDRCAG3.cer
  openssl x509 -inform DER -in ~/AppleWWDRCAG3.cer -noout -subject -fingerprint -sha256
  # M2 imports this after unlocking the login keychain.
  ls -l ~/AppleWWDRCAG3.cer
  ```

  Expect `OU=G3` and fingerprint `DC:F2:18:78:C7:7F:41:98:E4:B4:61:4F:03:D6:96:D8:9C:66:C6:60:08:D4:24:4E:1B:99:16:1A:AC:91:60:1F`.

- [ ] Import it and authorise the build tools {#m2 who=laptop hosts=mac}

  First write the import script on the host (over SSH). It prompts for the `.p12` password and the `brianduff` login password without echoing, imports the identity, runs `set-key-partition-list` (which lets `codesign` use the key with no dialog), and on success deletes the `.p12` and itself. A wrong password changes nothing.

  ```sh
  umask 077; cat > ~/import-identity.zsh <<'EOS'
  #!/bin/zsh
  K=~/Library/Keychains/login.keychain-db
  F=~/apple-distribution.p12
  [ -f $F ] || { echo "Missing $F: nothing to import."; exit 1; }
  read -s "P12PW?p12 password: " </dev/tty; echo
  read -s "LOGINPW?login password: " </dev/tty; echo
  security unlock-keychain -p "$LOGINPW" $K || { echo "Login password not accepted. Nothing changed."; exit 1; }
  security find-certificate -a -Z $K | grep -q DCF21878C77F4198E4B4614F03D696D89C66C66008D4244E1B99161AAC91601F || security import ~/AppleWWDRCAG3.cer -k $K || exit 1
  security import $F -k $K -P "$P12PW" -T /usr/bin/codesign -T /usr/bin/security || { echo "Import failed. $F kept."; exit 1; }
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$LOGINPW" $K >/dev/null || { echo "Authorising codesign failed. $F kept."; exit 1; }
  unset P12PW LOGINPW
  rm -f $F $0
  security find-identity -v -p codesigning | tail -2
  EOS
  ```

  Then run it from the laptop, as a script (pasted after a `read`, following lines can be swallowed as the password):

  ```sh
  ssh -t <host> 'zsh ~/import-identity.zsh'
  ```

  Expect `1 identity imported.`, then `1 valid identities found`.

- [ ] Check signing the way the agents will use it {#m3 who=claude hosts=mac}

  Must run inside the GUI session, where the agents live, so it runs as a one-shot LaunchAgent that removes itself. A plain SSH shell sees the keychain locked and fails with `errSecInternalComponent` even on a good host. The signature attempt is cut off after 15 seconds so a hidden prompt cannot hang it.

  ```sh
  security find-identity -v -p codesigning
  cat > /tmp/cstest.sh <<'EOS'
  #!/bin/bash
  cp /bin/ls /tmp/cstest
  /usr/bin/perl -e 'alarm 15; exec @ARGV' /usr/bin/codesign -f -s "Apple Distribution: Brian Duff (6ZYE3S7J62)" /tmp/cstest > /tmp/cstest.out 2>&1
  echo "codesign rc=$?" >> /tmp/cstest.out
  /usr/bin/codesign -dv /tmp/cstest 2>&1 | grep TeamIdentifier >> /tmp/cstest.out
  echo done >> /tmp/cstest.out
  EOS
  cat > /tmp/local.cstest.plist <<'EOS'
  <?xml version="1.0" encoding="UTF-8"?>
  <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
  <plist version="1.0"><dict>
    <key>Label</key><string>local.cstest</string>
    <key>ProgramArguments</key><array><string>/bin/bash</string><string>/tmp/cstest.sh</string></array>
    <key>RunAtLoad</key><true/>
  </dict></plist>
  EOS
  rm -f /tmp/cstest.out
  launchctl bootstrap gui/$(id -u) /tmp/local.cstest.plist
  for i in $(seq 1 22); do grep -q '^done' /tmp/cstest.out 2>/dev/null && break; sleep 1; done
  cat /tmp/cstest.out
  launchctl bootout gui/$(id -u)/local.cstest
  rm -f /tmp/cstest /tmp/cstest.sh /tmp/cstest.out /tmp/local.cstest.plist
  ```

  Expect `codesign rc=0` and `TeamIdentifier=6ZYE3S7J62`. `rc=142` means it waited on a prompt: do M4. `CSSMERR_TP_NOT_TRUSTED` means Apple's WWDR intermediate is missing: repeat M1/M2 so the intermediate is imported into the unlocked keychain.

- [ ] Re-authorise the key after every Xcode update {#m4 who=laptop hosts=mac}

  In an SSH session on each Mac, then repeat M3:

  ```sh
  read -s "LOGINPW?login password: "; echo
  K=~/Library/Keychains/login.keychain-db
  security unlock-keychain -p "$LOGINPW" $K
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$LOGINPW" $K >/dev/null; unset LOGINPW
  ```

  ```sh
  security find-identity -v -p codesigning
  ```

  Repeat M3 for the GUI-session signing result.

## I (continued). Start the prepared agents

Complete J and K, and M on Macs, before loading either agent queue. Keep Screen Sharing open for the first Mac jobs.

- [ ] Full Disk Access for `buildkite-agent`, only if a prompt names it {#i7 who=screen-sharing hosts=mac}

  Not part of the baseline. On 2026-12-08 Full Disk Access was granted to `buildkite-agent` while chasing job failures on the external-disk Macs; the real cause turned out to be the root-owned output-base symlink (F4), so the grant is probably unnecessary. If a privacy prompt does name `buildkite-agent`: System Settings › Privacy & Security › **Full Disk Access** › **+**, ⌘⇧G, the path the prompt names. The grant is tied to the versioned Homebrew Cellar path (`/opt/homebrew/Cellar/buildkite-agent@3/<version>/bin/buildkite-agent`), so it stops applying after `brew upgrade buildkite-agent@3` (N3). Full Disk Access has not reliably prevented removable-volume prompts on its own (README, "Mac worker volume stalls"); the volume probe (K5) is the safety net.

- [ ] Smoke-test on `bazel-any-test` {#i5 who=laptop hosts=mac}

  Create the build through the API (`bk build create` waits for a terminal and hangs in an agent session).

  ```sh
  install -m 644 ~/buildkite-staged/homebrew.mxcl.buildkite-agent@3-bazel-any.plist ~/Library/LaunchAgents/
  launchctl print gui/$(id -u)/homebrew.mxcl.buildkite-agent@3-bazel-any >/dev/null 2>&1 || launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/homebrew.mxcl.buildkite-agent@3-bazel-any.plist
  # Laptop
  bk api -X POST /pipelines/mono/builds -d '{"commit":"HEAD","branch":"main","message":"smoke: <host>","env":{"BUILDKITE_ANY_QUEUE":"bazel-any-test"}}' | jq -r '[.number,.state,.web_url] | @tsv'
  ```

  Expect `bazel-build-test` and `checks` green on `<host>-N-any` with no "building locally" annotation. Keep Screen Sharing open on the first job: answer any privacy prompt naming `buildkite-agent` (I7).

- [ ] Go live on both queues {#i6 who=claude hosts=mac}

  While the test agents are idle:

  ```sh
  sed -i '' 's/queue=bazel-any-test/queue=bazel-any/' /opt/homebrew/etc/buildkite-agent/buildkite-agent-bazel-any.cfg
  launchctl kickstart -k gui/$(id -u)/homebrew.mxcl.buildkite-agent@3-bazel-any
  install -m 644 ~/buildkite-staged/homebrew.mxcl.buildkite-agent@3.plist ~/Library/LaunchAgents/
  launchctl print gui/$(id -u)/homebrew.mxcl.buildkite-agent@3 >/dev/null 2>&1 || launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/homebrew.mxcl.buildkite-agent@3.plist
  ```

  The first `mac-app-build` on `<host>-1`/`-2` is the only check the `macos-arm64` agents get; watch it.

  ```sh
  grep -E '^(spawn|tags)=' /opt/homebrew/etc/buildkite-agent/*.cfg
  launchctl list | grep buildkite
  ```

- [ ] Start at boot and smoke-test {#i12 who=laptop hosts=beelink-ser,nuc11}

  `buildkite-agent.service` is a system unit: it starts at boot with nobody logged in, and must stay that way (no lingering for `buildkite-agent`).

  ```sh
  sudo systemctl unmask buildkite-agent.service
  sudo systemctl enable --now buildkite-agent
  systemctl is-enabled buildkite-agent; systemctl is-active buildkite-agent
  ```

  The smoke build uses `bazel-any-test`, with the existing fleet gate state from I10/J15 (and its complete map when enabled).

  From the laptop with A0's Buildkite credentials, create and inspect the smoke build:

  ```sh
  bk api -X POST /pipelines/mono/builds -d '{"commit":"HEAD","branch":"main","message":"smoke: <host>","env":{"BUILDKITE_ANY_QUEUE":"bazel-any-test"}}' | jq -r '[.number,.state,.web_url] | @tsv'
  ```

  Confirm `bazel-build-test` and `checks` are green on this host's test agent before I13.

- [ ] Go live {#i13 who=claude hosts=beelink-ser,nuc11}

  After I12's smoke build is green, while the agent is idle:

  ```sh
  sudo sed -i 's/queue=bazel-any-test/queue=bazel-any/' /etc/buildkite-agent/buildkite-agent.cfg
  sudo systemctl restart buildkite-agent
  sudo grep -E '^(name|spawn|tags)=' /etc/buildkite-agent/buildkite-agent.cfg
  systemctl is-active buildkite-agent
  ```

## L. Prove it, then lock it down

- [ ] Reboot and check that everything comes back unattended {#l1 who=claude hosts=mac}

  When the agents are idle, initiate the restart from the laptop (SSH may disconnect). Wait for the machine to return, then run the checks:

  ```sh
  ssh <host> 'sudo shutdown -r now'
  ```

  ```sh
  ssh <host> 'stat -f %Su /dev/console; uptime; launchctl list | grep -E "buildkite|nativelink|beszel|node_exporter|fseventsd"; sudo launchctl print system/com.brianduff.fseventsd-watchdog | grep "state ="; tailscale status | head -1; mount | grep /Volumes/; pmset -g | grep -E " sleep|autorestart"; grep -a "Worker registered with scheduler" ~/Library/Logs/nativelink/nativelink.log | tail -1 | cut -c1-60'
  bk agent list --per-page 100 | jq -r '.[] | select(.name|startswith("<host>")) | [.name,.connection_state] | @tsv'
  ```

  Expect console owner `brianduff`, eight launchd jobs with a PID (two Buildkite, the worker, the volume probe, Beszel, node_exporter, the fseventsd monitor, SwiftBar's launcher), the watchdog running, external disks mounted, `sleep 0`, a `Worker registered` line stamped after the restart (this is what proves the Local Network grant), and every agent connected.

- [ ] Reboot and check that everything comes back unattended {#l5 who=claude hosts=beelink-ser,nuc11}

  When the agents are idle, initiate the restart from the laptop (SSH may disconnect). Wait for the machine to return, then run the checks:

  ```sh
  ssh <host> 'sudo shutdown -r now'
  ```

  ```sh
  ssh <host> 'export XDG_RUNTIME_DIR=/run/user/$(id -u); uptime; findmnt -no SOURCE,FSTYPE /mnt/ssd; systemctl is-active buildkite-agent beszel-agent tailscaled ufw prometheus-node-exporter | tr "\n" " "; systemctl --user is-active nativelink-worker nativelink-sandbox-status | tr "\n" " "; loginctl show-user bduff -p Linger; systemctl --failed --no-legend | wc -l'
  bk agent list --per-page 100 | jq -r '.[] | select(.name|startswith("<host>")) | [.name,.connection_state] | @tsv'
  ```

  Expect everything active with nobody logged in, `Linger=yes`, no failed units, and every agent connected.

- [ ] Verify graceful scheduler drain and clean worker stop/resume (Azure Spot) {#l7 who=laptop hosts=azure-spot}

  Stopping `nativelink-worker.service` directly aborts in-flight actions with `(Exit 9)`. Before any planned stop, reboot, or maintenance on `<host>`, drain its worker ID through `headcrash`'s loopback admin API (`/set_drain_worker/<worker_id>/1`), wait for `running_actions == 0`, then stop the user service and confirm removal from `/workers`. Re-start afterwards to confirm clean re-registration. The restarted worker comes back quarantined, so the block ends by probing and releasing it (J27).

  ```sh
  set -euo pipefail
  SCHEDULER='MAIN_SCHEDULER'
  export SCHEDULER
  # Laptop: drain <host> on headcrash's loopback admin endpoint
  ssh headcrash "SCHEDULER='$SCHEDULER' HOST='<host>' python3 - <<'PY'
  import json, os, time, urllib.parse, urllib.request
  host = os.environ['HOST']
  env = dict(line.split('=', 1) for line in open(os.path.expanduser('~/nativelink-macos-hub/hub.env')) if '=' in line and not line.startswith('#'))
  base = f\"http://{env['NL_HUB_ADMIN_LISTEN'].strip()}/admin/scheduler/{os.environ['SCHEDULER']}\"
  opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
  def workers():
      with opener.open(base + '/workers', timeout=10) as r:
          return json.load(r)
  matches = [w for w in workers() if (w.get('platform_properties') or {}).get('worker-host') == host]
  assert len(matches) == 1, f'Expected 1 registered worker for {host}, got {len(matches)}'
  wid = matches[0]['id']
  path = f'/set_drain_worker/{urllib.parse.quote(wid, safe=\"\")}/1'
  opener.open(urllib.request.Request(base + path, data=b'', method='POST'), timeout=10).read()
  deadline = time.monotonic() + 2700
  while time.monotonic() < deadline:
      cur = [w for w in workers() if w['id'] == wid]
      assert len(cur) == 1 and cur[0]['is_draining'], cur
      if cur[0]['running_actions'] == 0:
          print('DRAINED_OK', wid)
          break
      time.sleep(2)
  else:
      raise SystemExit('Timed out waiting 45m for worker drain')
  PY"
  ssh <host> 'export XDG_RUNTIME_DIR=/run/user/$(id -u); systemctl --user stop nativelink-worker.service'
  ssh headcrash "SCHEDULER='$SCHEDULER' bash -s" <<'SH'
  set -euo pipefail
  set -a; . ~/nativelink-macos-hub/hub.env; set +a; curl -fsS "http://$NL_HUB_ADMIN_LISTEN/admin/scheduler/$SCHEDULER/workers" | jq -e 'all(.[]; .platform_properties["worker-host"] != "<host>")'
  SH
  if [ "${RESUME:-1}" = 1 ]; then
  ssh <host> 'export XDG_RUNTIME_DIR=/run/user/$(id -u); systemctl --user start nativelink-worker.service'
  ssh headcrash "SCHEDULER='$SCHEDULER' bash -s" <<'SH'
  set -euo pipefail
  set -a; . ~/nativelink-macos-hub/hub.env; set +a; curl -fsS "http://$NL_HUB_ADMIN_LISTEN/admin/scheduler/$SCHEDULER/workers" | jq -er '.[] | select(.platform_properties["worker-host"] == "<host>") | [.id, .is_draining, .running_actions] | @tsv'
  SH
  ~/.config/ci-runbook/spot-requalify.sh <host>
  fi
  ```

- [ ] Verify involuntary Spot eviction (deallocate) and cold ephemeral SSD rejoin (Azure Spot) {#l8 who=laptop hosts=azure-spot}

  Azure Spot gives at most ~30 s of Scheduled Events `Preempt` notice (`169.254.169.254/metadata/scheduledevents`), shorter than many compiles, so involuntary eviction must be proven harmless directly:

  1. **Check forced-eviction headroom on `headcrash` first.** `hub-health.sh` marks the hub `UNHEALTHY` if **more than 2** workers are evicted for silence in a 600 s window (`NL_HEALTH_MAX_FORCED_EVICTIONS=2`). Confirm `forced evictions` is `0` before drilling an ungraceful stop, and never drill two Spot VMs simultaneously while another eviction is in the 10-minute window.
  2. **Simulate involuntary preemption.** Quarantine `<host>` first so it gets no new ordinary tests, let its running ones finish, then deallocate the VM (E10, first block) **without** running L7's drain, discarding the local NVMe disks while retaining the persistent OS disk (`evictionPolicy=Deallocate`).
  3. **Verify hub eviction within ~35 s (`worker_timeout_s = 30 s`).** Confirm `<host>` disappears from `/workers` on `headcrash` and `hub-health.sh` remains `healthy` (because `NL_HEALTH_EXPECTED_WORKERS` was not incremented and forced evictions stayed `<= 2`).
  4. **Start/reallocate the VM and verify unattended cold rejoin.** Confirm `nativelink-ephemeral.service` formatted one of the blank replacement NVMe disks (`ext4`, `large_dir`, `LABEL=nl_ephemeral`), recreated `/mnt/ephemeral/nativelink-linux-worker/v1.8/{content,tmp,work}` and `.ready` with zero worker writes on `/`, brought `tailscaled`, `ufw`, `prometheus-node-exporter`, `nativelink-sandbox-sync.timer`, `nativelink-sandbox-status.service`, and `nativelink-worker.service` back active with nobody logged in (`Linger=yes`, `hostnamectl --static` preserved as `<host>`), and registered a new `<host>-<uuid>` at the hub.
  5. **Probe, then release quarantine.** The replacement connection is quarantined and takes no ordinary tests. `spot-requalify.sh` runs the pinned J25 test probe against the cold local CAS and releases the host only if it passes. **Do this after every real eviction too, not only in this drill.** If the hub restarted in the meantime, repeat J26 first.

  ```sh
  set -euo pipefail
  SCHEDULER='MAIN_SCHEDULER'
  # 1. Pre-drill hub health baseline on headcrash (must show "0 forced evictions")
  ssh headcrash "SCHEDULER='$SCHEDULER' bash -s" <<'SH'
  set -euo pipefail
  set -a; . ~/nativelink-macos-hub/hub.env; set +a; ~/nativelink-macos-hub/hub-health.sh --journal-unit nativelink-macos-hub.service
  SH
  # 2. Take ordinary tests off <host>
  ssh headcrash 'python3 - quarantine <host>' < ~/.config/ci-runbook/spot-admin.py
  ```

  Deallocate `<host>` with the first block of E10 (no drain) and wait at least 35 seconds, then check `headcrash`:

  ```sh
  set -euo pipefail
  SCHEDULER='MAIN_SCHEDULER'
  ssh headcrash "SCHEDULER='$SCHEDULER' bash -s" <<'SH'
  set -euo pipefail
  set -a; . ~/nativelink-macos-hub/hub.env; set +a; curl -fsS "http://$NL_HUB_ADMIN_LISTEN/admin/scheduler/$SCHEDULER/workers" | jq -e 'all(.[]; .platform_properties["worker-host"] != "<host>")'; ~/nativelink-macos-hub/hub-health.sh --journal-unit nativelink-macos-hub.service
  SH
  ```

  Start `<host>` with the second block of E10, which waits for it to return on Tailscale, then verify the cold rejoin, probe it and release its quarantine:

  ```sh
  set -euo pipefail
  ssh <host> 'export XDG_RUNTIME_DIR=/run/user/$(id -u); test "$(hostnamectl --static)" = "<host>"; findmnt -no SOURCE,FSTYPE,LABEL /mnt/ephemeral; test -f /mnt/ephemeral/nativelink-linux-worker/.ready; systemctl is-active nativelink-ephemeral tailscaled ufw prometheus-node-exporter | tr "\n" " "; systemctl --user is-active nativelink-worker nativelink-sandbox-status nativelink-sandbox-sync.timer | tr "\n" " "; loginctl show-user bduff -p Linger; test "$(systemctl --failed --no-legend | wc -l)" -eq 0'
  ~/.config/ci-runbook/spot-requalify.sh <host>
  ```

- [ ] Verify fail-closed refusal when the ephemeral SSD mount is absent (Azure Spot) {#l9 who=claude hosts=azure-spot}

  Prove that if the disposable SSD ever fails to mount after reallocation, `nativelink-worker.service` refuses to start (`AssertPathIsMountPoint=/mnt/ephemeral` fails at the unit boundary and `check-ephemeral-ready.py` exits `78` with `RestartPreventExitStatus=78`), writes nothing to `/`, and never registers a broken worker with `headcrash`. Drain via L7 first if the worker is carrying actions.

  ```sh
  set -euo pipefail
  export XDG_RUNTIME_DIR=/run/user/$(id -u)
  systemctl --user stop nativelink-worker.service
  # Match J25's workspace and startup options to address the same server.
  cd "$HOME/mono-re"
  bazel --nohome_rc --output_user_root=/mnt/ephemeral/bazel-gate/output --bazelrc=.ci.bazelrc shutdown || exit 1
  sudo umount /mnt/ephemeral || exit 1
  if "$HOME/nativelink/check-ephemeral-ready.py" 2>/dev/null; then
    echo 'ERROR: check-ephemeral-ready.py accepted unmounted /mnt/ephemeral'; exit 1
  fi
  if systemctl --user start nativelink-worker.service 2>/dev/null; then
    echo 'ERROR: worker started without /mnt/ephemeral mounted'; exit 1
  fi
  test "$(systemctl --user is-active nativelink-worker.service || true)" != active
  test ! -e /mnt/ephemeral/nativelink-linux-worker
  sudo systemctl restart nativelink-ephemeral.service
  findmnt -no SOURCE,FSTYPE,LABEL /mnt/ephemeral
  systemctl --user reset-failed nativelink-worker.service 2>/dev/null || true
  systemctl --user start nativelink-worker.service
  systemctl --user is-active nativelink-worker.service
  ```

  The restarted worker is quarantined again. From the laptop, probe and release it:

  ```sh
  ~/.config/ci-runbook/spot-requalify.sh <host>
  ```

- [ ] Make SSH key-only {#l2 who=claude}

  Optional, before L3. Write the early drop-in so later distro defaults cannot re-enable passwords. Validate and inspect the effective settings before closing the current session; confirm a second key-based login still works.

  ```sh
  printf 'PasswordAuthentication no\nKbdInteractiveAuthentication no\n' | sudo tee /etc/ssh/sshd_config.d/00-ci-key-only.conf
  sudo /usr/sbin/sshd -t || exit 1
  if [ "$(uname -s)" = Linux ]; then sudo systemctl reload ssh; fi
  sudo /usr/sbin/sshd -T | grep -E '^(passwordauthentication|kbdinteractiveauthentication) '
  ```

  Both values must be `no`. From the laptop:

  ```sh
  ssh -o BatchMode=yes <host> 'hostname; id -un'
  ```

- [ ] Remove the setup sudo rule {#l3 who=claude hosts=mac,beelink-ser,nuc11}

  (As of 2026-12-09 headcrash still has its `ci-bootstrap` rule.)

  ```sh
  sudo rm -f /etc/sudoers.d/ci-bootstrap
  sudo -k; sudo -n true 2>/dev/null || echo "sudo asks for a password again"
  ```

  If `sudo -n true` still succeeds, inspect the remaining sudo rules interactively; do not tick this step while another unrestricted setup grant remains.

- [ ] Remove `/etc/sudoers.d/ci-bootstrap` safely on a cloud image (Azure Spot) {#l6 who=laptop hosts=azure-spot}

  Remove B4's `/etc/sudoers.d/ci-bootstrap`. On Ubuntu cloud images, `/etc/sudoers.d/90-cloud-init-users` also grants `NOPASSWD:ALL` because SSH-key-provisioned accounts start with no password (`NP` or `L` in `passwd -S bduff`). Never delete `90-cloud-init-users` unless `passwd -S bduff` confirms an interactive password (`P`) is set first, or `bduff` will permanently lose `sudo`.

  ```sh
  ssh -t <host> 'sudo rm -f /etc/sudoers.d/ci-bootstrap; STATUS=$(sudo passwd -S bduff | awk "{print \$2}"); echo "bduff password status: $STATUS"; if [ "$STATUS" = "P" ]; then sudo rm -f /etc/sudoers.d/90-cloud-init-users && sudo -k && { sudo -n true 2>/dev/null && exit 1 || echo "PASSWORD_SUDO_LOCKED_OK"; }; else echo "Retaining 90-cloud-init-users until an interactive password is set with sudo passwd bduff"; fi'
  ```

- [ ] Point SSH at the Tailscale name {#l4 who=laptop}

  After E has joined the tailnet and the reboot check (L1, L5, or L8) passed, update the managed entry from B1, B6, or B7 on the laptop. With the laptop on the same tailnet, MagicDNS resolves the bare name `<host>`, so the default (`MODE='magicdns'`) removes the `HostName` line and the entry's `Host <host>` name does the work. Use `MODE='fqdn'` only if the bare name does not resolve; it sets `HostName <host>.taildbc1e.ts.net`. Either way only this host's entry changes and a repeat run gives the same file. Verify the effective name and connectivity before considering the switch complete. On Azure Spot hosts, remove any temporary `ci-bootstrap-ssh` UFW rule once Tailscale SSH login succeeds; A20 already checked that the Azure security group allows nothing in.

  ```sh
  HOST='<host>' MODE='magicdns' python3 - <<'PY'
  import os, re
  from pathlib import Path
  host, mode = os.environ['HOST'], os.environ['MODE']
  assert mode in ('magicdns', 'fqdn')
  p = Path.home() / '.ssh/config.d' / ('ci-' + host)
  text = p.read_text()
  assert text.startswith('Host ' + host + '\n'), 'Expected the managed entry from B1, B6, or B7'
  text = re.sub(r'(?mi)^\s*#?\s*HostName\s+.*\n', '', text)
  if mode == 'fqdn':
      text = text.replace('Host ' + host + '\n', 'Host ' + host + '\n  HostName ' + host + '.taildbc1e.ts.net\n', 1)
  p.write_text(text)
  print(text)
  PY
  ssh -G <host> | grep '^hostname '
  ssh -o BatchMode=yes <host> hostname
  ```

- [ ] Single-VM soak gate before onboarding `balveda` (Azure Spot) {#l10 who=laptop hosts=horza}

  Complete and soak `horza` on the verified test-only route before creating `balveda`:

  1. `horza` passed E9 (sustained upload), J25 (pinned test probe, pinned compile refused), J27 (quarantine released), L7 (graceful drain), L8 (ungraceful Spot deallocate + cold ephemeral SSD rejoin + probe and release), and L9 (fail-closed unmounted check).
  2. Under representative test-only traffic, measure physical block usage of `content` and uncounted `content.exec` on `/mnt/ephemeral/nativelink-linux-worker/v1.8` (`du -sB1`: allocated blocks in bytes; never `-b` or `--apparent-size`) and confirm `/mnt/ephemeral` maintains at least `15%` (`~129 GiB`) free space with zero `No space left on device (os error 28)` lines. Keep the conservative `240 GiB` (`257698037760` B) `ext4` cap unless the observed `content.exec / content` ratio (or a verified CoW reflink filesystem) proves a higher cap within the provisional `450 GiB` (`483183820800` B) proposal cannot breach `85%` volume occupancy (`mono#5371`).
  3. Worker and hub journals show zero compressed ByteStream upload timeouts/decode errors across the private Azure-to-hub link, `headcrash` 5-minute WAN/Tailscale egress stays within the `mono#5371` 70% home-upload budget (warm `horza`'s cache before bringing `balveda` online so two cold caches never burst simultaneously), and `hub-health.sh` on `headcrash` stayed healthy (`forced evictions <= 2` per 600 s window).

  ```sh
  ssh horza 'df -h /mnt/ephemeral /; du -sh /mnt/ephemeral/nativelink-linux-worker/v1.8/*; du -sB1 /mnt/ephemeral/nativelink-linux-worker/v1.8/content /mnt/ephemeral/nativelink-linux-worker/v1.8/content.exec 2>/dev/null || true; journalctl --user -u nativelink-worker --since -1h --no-pager | grep -cE "os error 28|executable-variant copy failed|ByteStream" || true'
  ssh headcrash "bash -s" <<'SH'
  set -euo pipefail
  set -a; . ~/nativelink-macos-hub/hub.env; set +a; ~/nativelink-macos-hub/hub-health.sh --journal-unit nativelink-macos-hub.service
  SH
  ```

## N. Keeping hosts current

These are ongoing maintenance procedures rather than per-host onboarding steps (so they are not tickable and do not count toward onboarding completion). After L3, root changes require a human over `ssh -t`. For agent-run maintenance, first repeat B3/B4 and finish with L3; the initial setup sudo grant is no longer present.

### N1. Upgrade workers only through the release pipeline

Merge to main and inspect the automatic worker rollout in the "NativeLink release" build. Never copy a binary into `~/nativelink/nativelink` by hand on a host that is in `hosts.json`. The next successful release also installs the bounded worker log (`com.brianduff.nativelink-log`, 32 MiB × 8) on every Mac.

### N2. Change slots or store caps through `hosts.json`

From a laptop main checkout, prepare a PR changing only the desired host's capacity. Preserve its other fields and record the prior slot count. On Linux, re-run J14 on the host as `bduff` with `SLOTS=<slots>` before approving any slot increase so `memory.conf` matches the new slot count. For `ethicsgradient` also pass `MEMORY_HIGH_GIB=36 MEMORY_MAX_GIB=40` (the measured exception documented in J14), or the RAM guard will reject the per-slot limits. The gated N1 rollout applies the inventory after merge; never edit the running worker's plist/config to change capacity.

```sh
REPO='<absolute-mono-checkout>' HOST='<host>' SLOTS='<slots>' CAP='<store-cap-bytes>' python3 - <<'PY'
import json, os
from pathlib import Path
p = Path(os.environ['REPO']) / 'tools/remote-execution/nativelink/release/hosts.json'
doc = json.loads(p.read_text())
host, = [h for h in doc['hosts'] if h['name'] == os.environ['HOST']]
slots, cap = int(os.environ['SLOTS']), int(os.environ['CAP'])
assert slots > 0 and cap > 0
if host['slots'] != slots: host['previous_slots'] = host['slots']
host.update(slots=slots, store_cap=cap)
p.write_text(json.dumps(doc, indent=2) + '\n')
print(json.dumps(host, indent=2))
PY
bazel test //tools/remote-execution:release_test
```

### N3. Re-grant Full Disk Access after `brew upgrade buildkite-agent@3` (macOS)

Only on a Mac where I7 granted it: the grant names the versioned Cellar path and stops applying after an upgrade.

### N4. Re-authorise signing after an Xcode update (macOS)

Run M4 on every Mac, then M3, and re-check J4.

### N5. Check external disks after a Mac restarts (macOS)

```sh
mount | grep /Volumes/
diskutil info /Volumes/ssd | grep -E 'Volume Name|Mount Point'
```

On hosts with external output bases, also verify F4's symlink resolves to the mounted target before trusting the host.

### N6. After a power cut, power on any Linux host that did not come back (Linux)

Every Mac should be back within minutes (`autorestart`, auto-login). A Linux host that is not on the tailnet did not power on: press its button, then check its firmware setting (A8).

### N7. Change the hub only by the README's procedure (headcrash)

Config, binary and units on headcrash follow `tools/remote-execution/README.md`, "Installing or updating hub files" and "Updating the hub's binary". A hub restart fails every remote action in flight on both operating systems.

### N8. High `XprotectService`/`syspolicyd` CPU on a Mac worker, or a rollout that names a Mac as missing the Developer Tools grant (macOS)

Symptom: `ps axo pcpu,time,comm -r | head` on the Mac lists `syspolicyd` and/or `XprotectService` near the top while builds run, or `XprotectService` has tens of CPU-hours; or a NativeLink rollout finished with the Buildkite annotation "these Mac workers are not shown to hold the Developer Tools grant" naming the host.

Cause: macOS security-assesses the first execution of every new executable, and worker actions run thousands. The `nativelink` binary is only exempt when it holds the Developer Tools grant (J5 item 1). On 2026-12-10 all eight Macs were missing it; granting it and restarting the worker took `XprotectService` to about 0 CPU-seconds and `syspolicyd` to a few percent.

Fix, on the named Mac (Screen Sharing): System Settings › Privacy & Security › Developer Tools › **+** › ⌘⇧G › `/Users/brianduff/nativelink/nativelink` › switch on, then restart the worker with `launchctl kickstart -k gui/$(id -u)/com.brianduff.nativelink`. Re-run the check from J5 item 1 step 6 to confirm; it does not need a new rollout.

What the rollout check does: after each Mac's deploy has gone healthy, it runs a batch of 100 freshly written, uniquely signed executables as an action on that exact worker and compares the `syspolicyd` plus `XprotectService` CPU time. More than 10 ms of net daemon CPU per executable (best of three attempts) means assessments are still running. The deploy is not rolled back and the other hosts still roll out; the step then fails and annotates the build. A Mac whose measurement cannot be taken (no `ps` output, `syspolicyd` restarted mid-measurement, the batch action failed) fails the same way, with that reason in the log, rather than being skipped. If the annotation appears on the first release after a grant, the grant did not survive the binary replacement: re-grant and restart as above, and check that `codesign -dv ~/nativelink/nativelink` still shows `TeamIdentifier=6ZYE3S7J62` and identifier `com.brianduff.nativelink`.

### N9. Drain, post-eviction check, and teardown of an Azure Spot worker (Linux)

Azure Spot workers (`horza`, `balveda`) are outside the static `hosts` list in `release/hosts.json`, the static `node` scrape job, `NATIVELINK_DEPLOY_KNOWN_HOSTS`, `NL_HEALTH_EXPECTED_WORKERS`, and `CI_LINUX_SANDBOX_STATUS_URLS`, and run no Buildkite agent. Their `node-ephemeral` scrape targets match `ephemeral_hosts` and may be down while the VMs are off.

- **Planned maintenance or binary upgrade:** run the L7 shell block with `RESUME=0` (keep its `set -euo pipefail`), draining the worker via `headcrash`'s loopback admin API as in L7 (`POST /admin/scheduler/MAIN_SCHEDULER/set_drain_worker/<worker_id>/1`, wait for `running_actions == 0`), stop `nativelink-worker.service`, apply the update (for a NativeLink fleet upgrade, repeat J20 with the newly approved `<build>-<commit>` bundle while stopped), produce a new routing attestation and re-run J24's admission check, start `nativelink-worker.service`, then run `~/.config/ci-runbook/spot-requalify.sh <host>` to probe and release it.
- **Involuntary Spot eviction recovery:** when Azure preempts (`Deallocate`) a Spot VM, `headcrash` evicts the silent worker after `worker_timeout_s` (30 s). Check `hub-health.sh` on `headcrash` (`forced evictions` must stay `<= 2` per 600 s; if repeated rapid preemption flaps the VM more than twice in 10 minutes, leave the VM deallocated until capacity stabilizes so `hub-health.sh` is not tripped). After starting/reallocating the VM, run L8's post-reallocation check (`findmnt /mnt/ephemeral`, `.ready`, active units), then `~/.config/ci-runbook/spot-requalify.sh <host>`. The rejoined worker stays quarantined, and takes no ordinary tests, until that passes.
- **Hub restart or rollout:** the live spillover switch returns to its config default and every Spot worker reconnects quarantined. Produce a new routing attestation (J24), repeat J26, then run `~/.config/ci-runbook/spot-requalify.sh <host>` for each Spot host.
- **Take Spot out of use quickly:** use J26's off switch. Tests stay on local workers, and the VMs can stay connected.
- **Permanent teardown:**
  1. If the VM is online and registered with `headcrash`, run L7 with `RESUME=0` (`running_actions == 0` and removal verified); only after that shell succeeds, disable its user units so a late reboot cannot rejoin:
     ```sh
     ssh <host> 'export XDG_RUNTIME_DIR=/run/user/$(id -u); systemctl --user disable --now nativelink-worker.service nativelink-sandbox-sync.timer nativelink-sandbox-status.service'
     ```
  2. Confirm `headcrash` no longer lists `<host>` in `/admin/scheduler/MAIN_SCHEDULER/workers` and `hub-health.sh` reports `healthy`.
  3. Remove `<host>`'s `ephemeral_hosts` entry from `release/hosts.json` and its `node-ephemeral` target from `prometheus/prometheus.yml` in the same change (delete the whole `node-ephemeral` job when removing the last Spot host), deploy the hub update, and confirm no other repository or fleet state references `<host>` (`release/hosts.json`, `prometheus/prometheus.yml`, `NATIVELINK_DEPLOY_KNOWN_HOSTS`, `NL_HEALTH_EXPECTED_WORKERS`, and Linux agents' `/etc/buildkite-agent/hooks/environment`).
  4. Log the node out of Tailscale (`ssh <host> 'sudo tailscale logout'`), delete `<host>` in the Tailscale admin console (and Beszel, if added), remove `~/.ssh/config.d/ci-<host>` on the laptop, and only then delete the Azure resources with N10.

### N10. Delete an Azure Spot VM and everything it costs (Linux)

Deletes `<host>`'s resource group, `ci-spot-<host>`: the VM, OS disk, public IP, network and cost alert. This cannot be undone, and the OS disk goes with it. The other Spot VM has its own group and is not touched. If the worker was ever connected to the hub, do N9's permanent teardown first. Replacing the VM with one of another size is the exception: follow N11, which keeps `<host>`'s inventory entries. If it only got as far as the network checks, log it out of Tailscale (`ssh <host> 'sudo tailscale logout'`), then delete `<host>` in the Tailscale admin console and `~/.ssh/config.d/ci-<host>` on the laptop.

Run the block once as it stands: it lists every resource it would delete and stops. Check the list, put the phrase it prints in `CONFIRM` and run it again. The phrase depends on the list, so it stops working if the contents of the group change in between. The block refuses a group that this runbook did not make or that holds anything not named after `<host>`. After deleting, it checks that nothing of `<host>`'s is left in the subscription.

```sh
HOST='<host>' CONFIRM='' python3 - <<'PY'
import hashlib, json, os, re, subprocess, sys, time
SUB, host = 'Boss', os.environ['HOST']
assert re.fullmatch(r'[a-z]+', host), f'bad host name {host!r}'
group = f'ci-spot-{host}'
budget = ('--resource-group', group, '--budget-name', f'{group}-monthly')

def az(*args, missing_ok=False):
    run = subprocess.run(['az', *args, '--subscription', SUB, '--only-show-errors', '-o', 'json'], stdout=subprocess.PIPE, text=True)
    if missing_ok and run.returncode == 3:  # the CLI's "not found" exit code
        return None
    if run.returncode:
        sys.exit(f'STOP: az {" ".join(args[:3])} failed (exit {run.returncode})')
    return json.loads(run.stdout) if run.stdout.strip() else None

def leftovers():
    """Anything of this host's, anywhere in the subscription."""
    return sorted(r['id'] for r in az('resource', 'list')
                  if r['resourceGroup'].lower() == group or (r.get('tags') or {}).get('ci-host') == host)

if az('group', 'exists', '--name', group):
    if (az('group', 'show', '--name', group).get('tags') or {}).get('ci-host') != host:
        sys.exit(f'STOP: {group} is not tagged ci-host={host}; it was not made by this runbook')
    resources = az('resource', 'list', '--resource-group', group)
    foreign = [r['id'] for r in resources if not re.fullmatch(re.escape(host) + r'([-_/].*)?', r['name'], re.IGNORECASE)]
    if foreign:
        sys.exit('STOP: the group holds resources that are not named after this host:\n  ' + '\n  '.join(foreign))
    has_budget = az('consumption', 'budget', 'show-with-rg', *budget, missing_ok=True) is not None
    listing = sorted(f"{r['type']}  {r['name']}" for r in resources)
    listing += [f'Microsoft.Consumption/budgets  {group}-monthly'] * has_budget + [f'Resource group  {group}']
    print(f'Will permanently delete from subscription {SUB}:')
    print('\n'.join('  ' + line for line in listing))
    phrase = f"delete {host} {hashlib.sha256(chr(10).join(listing).encode()).hexdigest()[:6]}"
    if os.environ['CONFIRM'] != phrase:
        sys.exit(f"NOT CONFIRMED, nothing was deleted. To delete all of the above, set CONFIRM='{phrase}' and run this again.")
    if has_budget:
        az('consumption', 'budget', 'delete-with-rg', *budget)
    az('group', 'delete', '--name', group, '--yes')
else:
    print(f'Resource group {group} does not exist; checking for leftovers')

for attempt in range(10):  # Azure's resource list can lag behind a deletion
    left = leftovers()
    if not left:
        break
    time.sleep(15)
if left or az('group', 'exists', '--name', group):
    sys.exit('STOP: still present, and possibly charged:\n  ' + '\n  '.join(left or [group]))
print('AZURE_TEARDOWN_OK', host)
PY
```

Charges already incurred can still appear on the bill for a day or two. Azure may also have created a `NetworkWatcherRG` group for the subscription; it is shared by both VMs, so leave it alone.

### N11. Replace an Azure Spot VM with one of another size (Linux)

Use this to change a Spot VM's size, for example `horza` from `Standard_D16ads_v5` to `Standard_F32ads_v7`. The VM is deleted and created again under the same name, so `<host>` keeps its name, resource group, region, tailnet name and hub registration. The new VM cannot be created beside the old one: the old one counts against the Spot vCPU quota even while deallocated, and the new size needs all of it. Nothing on the old VM needs saving. There is also no way to reserve Spot capacity before deleting it.

1. **Merge the size change first**, with the new size in A16, A18, A20 and C22 and the new `slots` in `release/hosts.json`, and work from a laptop checkout of `main` that contains it.
2. **Confirm it is drained and off.** If `<host>` is connected, run the L7 block with `RESUME=0`, then `ssh <host> 'export XDG_RUNTIME_DIR=/run/user/$(id -u); systemctl --user disable --now nativelink-worker.service'` and `ssh <host> 'sudo tailscale logout'`. If it is already deallocated, leave it that way.
3. **Confirm it is out of the hub.** This must print `0`:

   ```sh
   ssh headcrash 'set -a; . ~/nativelink-macos-hub/hub.env; set +a; curl -fsS "http://$NL_HUB_ADMIN_LISTEN/admin/scheduler/MAIN_SCHEDULER/workers"' | jq '[.[] | select(.platform_properties["worker-host"] == "<host>")] | length'
   ```

4. **Delete the VM and its OS disk** with N10, and only N10: not N9's permanent teardown, because `<host>` stays in `release/hosts.json` and `prometheus/prometheus.yml`. N10 removes the whole `ci-spot-<host>` group (VM, OS disk, public IP, network and cost alert), and A17 and A18 recreate it under the same names.
5. **Forget the old identity** before A19. Delete the old `<host>` machine in the Tailscale admin console, or the new VM joins as `<host>-1`. Run `ssh-keygen -R <host>` on the laptop to drop the old SSH host key, and keep `~/.ssh/config.d/ci-<host>`. The only secrets on the old VM (its Tailscale node key and SSH host keys) went with the disk; a Spot VM holds no Azure identity, GitHub key or Buildkite token.
6. **Create the new VM** with A16, which must show 32 Spot vCPUs free and neither the group nor the VM, then A17, A18, A19 and A20.
7. **Deploy the new slot count to the hub.** Approve `nativelink-hub-deploy` if that has not happened since the merge; it restarts the hub, which interrupts remote actions in flight. `ssh headcrash 'grep NL_HEALTH_EPHEMERAL_SPECS ~/nativelink-macos-hub/hub.env'` must show `<host>` with the new count (`horza:linux-x86_64:32`).
8. **Set it up and register it again.** Clear the host's ticks (`~/.local/state/ci-runbook/<host>.json`) and follow the order at the top of section A from its second item, including E3 (disable key expiry for the new tailnet machine), then C22 onwards through J24–J27 and L7–L9. L8 is what proves the new local disks come back after a deallocation.

**If Azure has no capacity for the new size**, A18 fails (for example `SkuNotAvailable` or `AllocationFailed`) and leaves the resource group, network and public IP without a VM. The hub, the tailnet and the repository are not affected by that. Either run A18 again later, or go back to `Standard_D16ads_v5`:

1. Run N10 to remove the partial group.
2. Revert the pull request that made the size change. One revert restores the size, 8 slots, the `32G`/`36G` memory limits and the checks together.
3. If the hub was already deployed with 32 slots, approve `nativelink-hub-deploy` for the revert so it expects 8 again.
4. Clear the old VM's ticks (`~/.local/state/ci-runbook/<host>.json`), then create the VM with A16–A20 from the reverted runbook and set it up as for a first VM.

The same applies if a later E10 start fails for lack of capacity: wait, or run N10 and go back.

### N12. Move Mac worker data (`NL_WORKER_DATA`) to `/Volumes/build-storage` (`arbitrary` first, then `determinist` and `rascal`) (macOS)

On the three 245.1 GB M6 minis (`arbitrary`, `determinist`, `rascal`), `/Volumes/ssd` is a 40 GB quota-limited APFS volume inside the internal container `disk3` (not an external drive), while `/Volumes/build-storage` is each machine's 2.0 TB external case-insensitive PCIe APFS SSD. `release/hosts.json` sets `data: "/Volumes/build-storage/nativelink/v1.8"`, `previous_data: "/Users/brianduff/nativelink/v1.8"`, and `canary_hosts: ["arbitrary"]`, so merging uploads two manual Buildkite block gates (`nativelink-canary-approve` for `arbitrary` alone, followed by `nativelink-remaining-approve` for `determinist`, `rascal`, and the rest of the fleet). Do not unblock a host's gate until steps 1–3 below are done on that host.

**What refuses a bad external volume, and what does not.** The rollout (`install.py` preflight and start) refuses a missing, unmounted or unwritable `/Volumes/build-storage`. Boot, login and launchd `KeepAlive` restarts run `nativelink` directly and do **not** repeat that check: a writable leftover directory at the mount point on the internal disk would be used without complaint, and an unwritable volume that already holds the worker directories may still register. After a restart or an enclosure fault, confirm `mount | grep ' on /Volumes/build-storage ('` on the host ([N5](#n5-check-external-disks-after-a-mac-restarts-macos)) before trusting the worker.

1. **One-time macOS Full Disk Access grant on the Mac (Screen Sharing + SSH check).**
   Read-only `TCC.db` inspection on 2026-12-29 showed `/Users/brianduff/nativelink/nativelink` holds `kTCCServiceDeveloperTool` (`auth_value=2`) on all three hosts, **but does not yet hold `kTCCServiceSystemPolicyAllFiles` (Full Disk Access)**. Open Screen Sharing (`open vnc://<host>.local`):
   1. System Settings › Privacy & Security › **Full Disk Access** › click **+**.
   2. Press **⌘⇧G** (Go to Folder), enter `/Users/brianduff/nativelink/nativelink`, press Return, select `nativelink`, click **Open**, and ensure its toggle is **On** (remove any stale ad-hoc `nativelink` row if listed; if asked to Quit & Reopen, click **Later** — the rollout drains and restarts the worker cleanly).
   3. Check System Settings › Privacy & Security › **Files & Folders**: if `nativelink` appears with a **Removable Volumes** toggle, turn it **On** as well. Never grant Full Disk Access to `/bin/bash`, `/bin/sh`, or `python3`.
   4. Confirm over SSH that both `kTCCServiceDeveloperTool` and `kTCCServiceSystemPolicyAllFiles` show `auth_value=2` (`Allowed`) for `/Users/brianduff/nativelink/nativelink` (requires Remote Login's "Allow full disk access for remote users" from A5):

      ```sh
      ssh <host> "sqlite3 '/Library/Application Support/com.apple.TCC/TCC.db' \"SELECT service, client, auth_value, auth_reason FROM access WHERE client LIKE '%nativelink%';\""
      ```

2. **Short read/write and metadata/clone speed check of `/Volumes/build-storage` before switching.**
   Run this self-cleaning check on `<host>` over SSH before unblocking `<host>`'s rollout. It verifies `/Volumes/build-storage` is mounted on an external APFS container distinct from `/System/Volumes/Data` and case-insensitive APFS, uses macOS `F_NOCACHE` (`fcntl` 48) so the 1 GiB sequential write + `fsync` and 1 GiB sequential read measure the real SSD rather than Unified Buffer Cache RAM, times 500 small-file creations + APFS `clonefile` copies + unlinks (exercising `store/content.exec` and action staging), and removes its temporary directory on exit:

   ```sh
   ssh <host> 'python3 - <<'\''PY'\''
   import ctypes, fcntl, os, plistlib, shutil, subprocess, tempfile, time
   from pathlib import Path

   vol = Path("/Volumes/build-storage")
   assert vol.is_dir() and os.path.ismount(vol), f"{vol} is not mounted"
   vinfo = plistlib.loads(subprocess.check_output(["diskutil", "info", "-plist", str(vol)]))
   dinfo = plistlib.loads(subprocess.check_output(["diskutil", "info", "-plist", "/System/Volumes/Data"]))
   assert vinfo.get("FilesystemType") == "apfs" and vinfo.get("FilesystemName") == "APFS", vinfo.get("FilesystemName")
   assert vinfo["APFSContainerReference"] != dinfo["APFSContainerReference"], "shares internal APFS container!"

   libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
   F_NOCACHE = 48
   size_mib = 1024
   chunk = os.urandom(4 * 1024 * 1024)
   work = Path(tempfile.mkdtemp(prefix=".nl-speed-check.", dir=vol))
   try:
       blob = work / "seq-1gib.bin"
       fd = os.open(blob, os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o600)
       fcntl.fcntl(fd, F_NOCACHE, 1)
       t0 = time.monotonic()
       for _ in range(size_mib // 4):
           os.write(fd, chunk)
       os.fsync(fd)
       os.close(fd)
       write_s = time.monotonic() - t0

       fd = os.open(blob, os.O_RDONLY)
       fcntl.fcntl(fd, F_NOCACHE, 1)
       t1 = time.monotonic()
       read_bytes = 0
       while True:
           buf = os.read(fd, 4 * 1024 * 1024)
           if not buf:
               break
           read_bytes += len(buf)
       os.close(fd)
       read_s = time.monotonic() - t1
       assert read_bytes == size_mib * 1024 * 1024

       t2 = time.monotonic()
       for i in range(500):
           src = work / f"f-{i}"
           dst = work / f"f-{i}.exec"
           src.write_bytes(b"#!/bin/sh\nexit 0\n")
           rc = libc.clonefile(os.fsencode(src), os.fsencode(dst), 0)
           if rc != 0:
               raise OSError(ctypes.get_errno(), "clonefile failed")
           dst.chmod(0o555)
           src.unlink()
           dst.unlink()
       meta_s = time.monotonic() - t2
       container = vinfo["APFSContainerReference"]
       print(
           f"{os.uname().nodename}: container={container} "
           f"seq_write={size_mib / write_s:.1f} MiB/s ({write_s:.2f}s) "
           f"seq_read={size_mib / read_s:.1f} MiB/s ({read_s:.2f}s) "
           f"500x_create_clone_unlink={meta_s:.2f}s ({500 / meta_s:.0f} ops/s)"
       )
   finally:
       shutil.rmtree(work, ignore_errors=True)
   PY'
   ```

   Expect several hundred MiB/s or higher on sequential write/read (`Protocol: PCI-Express` SSD) and `clonefile` succeeding (`500x_create_clone_unlink` under a couple of seconds). Stop and investigate the enclosure/cable if sequential throughput is USB-2-class (<100 MiB/s) or `clonefile` fails.

3. **Choose between starting with an empty store (recommended) vs copying `store/content`.**
   - **Option A — Start empty (recommended):** Do nothing before unblocking Buildkite. `install.py` drains the worker, creates `/Volumes/build-storage/nativelink/v1.8`, and starts the worker cold.
     - _Cost:_ Zero manual downtime and zero copy risk. Each worker's `WORKER_FAST_SLOW_STORE` (`worker-macos.json5`) is a read-through local cache (`fast_direction: "get"`) backed by `SHARED_CAS` on `rbe.local` over the wired LAN (~95–101 MB/s), so starting empty has **no correctness impact** and re-fetches hot inputs from `rbe.local` over the first builds (~40 GB / ~100 MB/s ≈ 7 minutes of cumulative LAN reads spread across early cache-miss actions).
   - **Option B — Pre-copy `store/content` (optional warm start):**
     - _Cost:_ Requires manually draining and stopping `<host>` before unblocking the rollout (~5–15 minutes while copying ~40 GB). **Never copy `work` or `store/tmp`, and omit `store/content.exec`:** `rsync`/`ditto` across volumes cannot preserve cross-file APFS clone sharing between `store/content` and `store/content.exec` (turning 40 GB physical into ~80 GB on destination), whereas copying only `store/content` keeps the 40 GB footprint and NativeLink recreates `content.exec` APFS clones lazily on demand. If you choose Option B, drain `<host>` on `headcrash` first, stop the LaunchAgent, copy `store/content`, restart the LaunchAgent so `fleet_ready` sees `<host>` online, and immediately unblock `<host>`'s deploy gate:

       ```sh
       # Optional Option B only — skip completely for Option A (recommended).
       ssh headcrash 'python3 - <host> <<'\''PY'\''
       import json, sys, time, urllib.parse, urllib.request
       host = sys.argv[1]
       base = "http://127.0.0.1:50071/admin/scheduler/MAIN_SCHEDULER"
       opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
       workers = json.loads(opener.open(base + "/workers", timeout=10).read())
       w, = [x for x in workers if (x.get("platform_properties") or {}).get("worker-host") == host]
       wid = w["id"]
       quoted = urllib.parse.quote(wid, safe="")
       opener.open(urllib.request.Request(f"{base}/set_drain_worker/{quoted}/1", data=b"", method="POST"), timeout=10).read()
       while True:
           cur, = [x for x in json.loads(opener.open(base + "/workers", timeout=10).read()) if x["id"] == wid]
           if cur["running_actions"] == 0:
               print("DRAINED", wid); break
           time.sleep(2)
       PY'
       ssh <host> 'bash -euo pipefail -c '\''
         mount | grep -q " on /Volumes/build-storage ("
         launchctl bootout "gui/$(id -u)/com.brianduff.nativelink" || true
         test ! -e /Volumes/build-storage/nativelink/v1.8
         mkdir -p /Volumes/build-storage/nativelink/v1.8-seed/store/content
         rsync -a "$HOME/nativelink/v1.8/store/content/" /Volumes/build-storage/nativelink/v1.8-seed/store/content/
         mv /Volumes/build-storage/nativelink/v1.8-seed /Volumes/build-storage/nativelink/v1.8
         launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist"
       '\'''
       ```

4. **Roll out and verify `arbitrary` first, then `determinist` and `rascal`.**
   1. Complete steps 1–2 on **`arbitrary`**, then click **Unblock** on **"Roll out NativeLink `<version>` to arbitrary?"** (`nativelink-canary-approve`) in the `main` Buildkite release build. `nativelink-deploy-canary` deploys only `arbitrary` (`controller.py deploy --hosts arbitrary`), updates `arbitrary`'s `volume-health.json` to monitor `/Volumes/build-storage` and `/Volumes/build-storage/nativelink/v1.8`, verifies `POST http://127.0.0.1:9111/check`, and runs `release-probe` plus the Developer Tools check while leaving `determinist` and `rascal` untouched. The deploy fails if the volume probe is not installed on the host (run `install-volume-probe.py` there first). If the job fails after the release is already installed (for example a missing Developer Tools grant or a lost agent), fix the cause and retry the same job: when every named host is at exactly this release, the retry verifies them instead of skipping, and passing it opens the next gate. If the controller reports an interrupted rollout, roll that host back first.
   2. Also refresh Beszel's `EXTRA_FILESYSTEMS` on `arbitrary` (K1 ran before `/Volumes/build-storage` existed, so Beszel currently charts only `/Volumes/ssd`):

      ```sh
      ssh arbitrary 'python3 - <<'\''PY'\''
      import os, plistlib
      from pathlib import Path
      p = Path.home() / "Library/LaunchAgents/dev.dubh.beszel-agent.plist"
      job = plistlib.loads(p.read_bytes())
      job.setdefault("EnvironmentVariables", {})["EXTRA_FILESYSTEMS"] = ",".join(
          path + "__" + Path(path).name
          for path in ("/Volumes/ssd", "/Volumes/build-storage")
          if os.path.ismount(path)
      )
      p.write_bytes(plistlib.dumps(job))
      print("EXTRA_FILESYSTEMS =", job["EnvironmentVariables"]["EXTRA_FILESYSTEMS"])
      PY
      launchctl bootout gui/$(id -u)/dev.dubh.beszel-agent 2>/dev/null || true
      launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.dubh.beszel-agent.plist'
      ```

   3. Verify `arbitrary` end-to-end — active plist path, volume probe `/check`, TCC attribution under a pinned remote build from a laptop `mono` checkout, worker logs, and container free space:

      ```sh
      # 1. Confirm active plist and volume probe health on arbitrary:
      ssh arbitrary 'plutil -extract EnvironmentVariables.NL_WORKER_DATA raw -o - ~/Library/LaunchAgents/com.brianduff.nativelink.plist; curl --max-time 8 -fsS -X POST http://127.0.0.1:9111/check; echo'

      # 2. In a second terminal, watch TCC logs on arbitrary while running a pinned remote build from your laptop mono checkout:
      ssh arbitrary '/usr/bin/log stream --level info --predicate '\''subsystem == "com.apple.TCC"'\'''
      # Laptop mono checkout:
      bazel test //tools/test-sandbox/... --nocache_test_results --remote_default_exec_properties=worker-host=arbitrary
      bazel build //tools/boss/engine/core:engine --remote_default_exec_properties=worker-host=arbitrary

      # 3. Confirm external store population, zero space/clone/TCC errors, and container free space:
      ssh arbitrary 'ls -la /Volumes/build-storage/nativelink/v1.8 /Volumes/build-storage/nativelink/v1.8/store; df -h /System/Volumes/Data /Volumes/build-storage /Volumes/ssd; diskutil apfs list | grep -E "Container disk|Capacity Free"; grep -acE "No space left|executable-variant copy failed|clonefile unavailable|Operation not permitted" ~/Library/Logs/nativelink/nativelink.log || true'
      ```

      Require `NL_WORKER_DATA` = `/Volumes/build-storage/nativelink/v1.8`, `"ok": true` from `127.0.0.1:9111/check` with `/Volumes/build-storage` and `/Volumes/build-storage/nativelink/v1.8` listed, remote actions succeeding with no TCC prompt on `arbitrary`'s screen, and zero error lines in `nativelink.log`.

   4. Let `arbitrary` soak through normal CI builds. Once proven, repeat steps 1–2 (and the Beszel `EXTRA_FILESYSTEMS` refresh above) on **`determinist`** and **`rascal`**, click **Unblock** on **"Roll out NativeLink `<version>` to remaining workers?"** (`nativelink-remaining-approve`), and repeat step 3's verification on `determinist` and `rascal` (`install.py` verifies `arbitrary` without restarting it again).

5. **How to go back (rollback to `/Users/brianduff/nativelink/v1.8`).**
   While `/Users/brianduff/nativelink/v1.8` is retained on the internal disk, you can roll back any individual host cleanly from `headcrash` without touching the others. Find the staged release directory on `<host>` (`ls -dt ~/nativelink/releases/* | head -1`), then on `headcrash` using the controller credentials:

   ```sh
   # On headcrash as nativelink-publisher (drains <host>, restores snapshotted plist with
   # NL_WORKER_DATA=/Users/brianduff/nativelink/v1.8, restores volume-health.json, and re-probes):
   sudo -u nativelink-publisher -H python3 -B /absolute/mono/tools/remote-execution/nativelink/release/controller.py \
     rollback --host <host> --release /Users/brianduff/nativelink/releases/<version> \
     --identity <deploy-key> --known-hosts <pinned-known-hosts> --team 6ZYE3S7J62
   ```

   Rollback restores the most recent `previous` snapshot, so it returns to the internal path only until another release is deployed on that host. Note that a subsequent `main` NativeLink release would re-apply `hosts.json`; to stay on the internal path across future releases, revert `<host>`'s `data` (and `previous_data`) in `tools/remote-execution/nativelink/release/hosts.json` and merge.

6. **When and how it is safe to delete `/Users/brianduff/nativelink/v1.8` (and old `~/.cache/repobin`).**
   Delete the old internal directory on `<host>` only after:
   - `<host>` has run through multiple real multi-slot CI builds on `/Volumes/build-storage/nativelink/v1.8` with zero TCC stalls/prompts, zero `"No space left"` / `clonefile` errors, and `POST http://127.0.0.1:9111/check` healthy; and
   - you no longer need one-command rollback to the warm internal store (note: `install.py cleanup_store` deliberately retains `previous_data` for as long as `"previous_data"` remains in `hosts.json`).

   Run this fail-closed check-and-delete block on `<host>` (refuses to delete unless the live plist points to `/Volumes/build-storage/nativelink/v1.8` and `lsof` finds zero open files under `~/nativelink/v1.8`):

   ```sh
   ssh <host> 'bash -euo pipefail -c '\''
     active=$(plutil -extract EnvironmentVariables.NL_WORKER_DATA raw -o - "$HOME/Library/LaunchAgents/com.brianduff.nativelink.plist")
     test "$active" = "/Volumes/build-storage/nativelink/v1.8"
     test -d /Volumes/build-storage/nativelink/v1.8/store/content
     old="$HOME/nativelink/v1.8"
     if [ -e "$old" ]; then
       if lsof +D "$old" >/dev/null 2>&1; then
         echo "STOP: open files still under $old" >&2
         exit 1
       fi
       rm -rf -- "$old"
     fi
     # Optional: while no Buildkite job is actively running repobin on this host, also reclaim ~9-11 GB
     # from the old internal ~/.cache/repobin (mono CI now uses /Volumes/build-storage/repobin-cache):
     if [ -d "$HOME/.cache/repobin" ] && ! lsof +D "$HOME/.cache/repobin" >/dev/null 2>&1; then
       rm -rf -- "$HOME/.cache/repobin"
     fi
     df -k /System/Volumes/Data /Volumes/build-storage
     diskutil apfs list | grep -E "Container disk|Capacity (In Use|Free)"
   '\'''
   ```

   Multiply `/System/Volumes/Data` `Available` KiB by `1024` (or read `Capacity Free` on `Container disk3`): expect **at least 40 GB (`40,000,000,000` B) free** (~63–113 GB free across `arbitrary`, `determinist`, and `rascal`, held regardless of how many worker slots are busy). Once all three hosts have soaked and cleaned up their old directories, remove `"canary_hosts"` and `"previous_data"` from `tools/remote-execution/nativelink/release/hosts.json` in a small follow-up PR so routine worker releases return to single-stage automatic rollout.

## O. Open remediation (current hosts)

These are one-off fixes for the existing fleet, found in the 2026-12-09 audit; remove a step from this section once it is fixed on every host it lists. These hosts have already passed L3: root changes are `who=laptop`, in an interactive `ssh -t <host>` session with the account password. For an agent to perform any `who=claude` maintenance, first repeat B3/B4 for that host and remove the temporary rule with L3 when finished. Source files require D5 (Mac) or D9 (Linux). O3 restores diziet before O7; do not use diziet as a copy source until then.

- [ ] Install the fseventsd watchdog on gravitas {#o1 who=laptop hosts=gravitas}

  Why: its installer was run without `sudo`, so the root LaunchDaemon and the `CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1` line in the Buildkite agent hook are missing. Run K4 with `sudo`, then verify:

  ```sh
  sudo launchctl print system/com.brianduff.fseventsd-watchdog | grep 'state ='
  /usr/bin/python3 ~/mono-re/tools/remote-execution/fseventsd/install-fseventsd-monitor.py --check
  grep -x 'export CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1' /opt/homebrew/etc/buildkite-agent/hooks/environment
  ```

- [ ] Install the fseventsd watchdog on killingtime {#o2 who=laptop hosts=killingtime}

  Why: same as O1 (installer run without `sudo`; LaunchDaemon and hook line missing). Run K4 with `sudo`, then verify:

  ```sh
  sudo launchctl print system/com.brianduff.fseventsd-watchdog | grep 'state ='
  /usr/bin/python3 ~/mono-re/tools/remote-execution/fseventsd/install-fseventsd-monitor.py --check
  grep -x 'export CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1' /opt/homebrew/etc/buildkite-agent/hooks/environment
  ```

- [ ] Power on diziet and bring it back into the fleet {#o3 who=at-mac hosts=diziet}

  Why: diziet was unreachable over SSH on 2026-12-09 and is not registered with the NativeLink hub (11 of 12 workers up). At the machine, check power and press the power button if it is off (see A8 and N6 for the firmware power-restore setting). Then confirm, from your laptop:

  ```sh
  ssh diziet 'uptime; tailscale status | head -1; systemctl --user is-active nativelink-worker.service'
  ssh diziet "journalctl --user -u nativelink-worker -n 50 --no-pager | grep 'Worker registered with scheduler'"
  ```

  Then run O7 for diziet before leaving the worker registered (J12: a worker without the sandbox must not register).

- [ ] Check and install the action sandbox on headcrash {#o4 who=claude hosts=headcrash}

  Why: the audit found the sandbox with the `bwrap --chdir` fix and its sync and status units on no Linux worker, although an earlier note says it was deployed here on 2026-12-01. First check which is true:

  ```sh
  cmp ~/nativelink/action-sandbox.sh "$HOME/mono-re/tools/test-sandbox/linux_remote_action_sandbox.sh" && echo SANDBOX_CURRENT
  grep -c -e '--chdir' ~/nativelink/action-sandbox.sh
  systemctl --user is-active nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  ```

  If any of these fails, install it as in J12, then verify with the three checks above and:

  ```sh
  curl --fail "http://<private ip>:9787/sandbox"
  ```

- [ ] Check and install the action sandbox on empiricist {#o5 who=claude hosts=empiricist}

  Why: as O4 (not found by the audit; earlier note says deployed 2026-12-01). Check, and if any check fails install as in J12:

  ```sh
  cmp ~/nativelink/action-sandbox.sh "$HOME/mono-re/tools/test-sandbox/linux_remote_action_sandbox.sh" && echo SANDBOX_CURRENT
  grep -c -e '--chdir' ~/nativelink/action-sandbox.sh
  systemctl --user is-active nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  curl --fail "http://<private ip>:9787/sandbox"
  ```

- [ ] Check and install the action sandbox on zoologist {#o6 who=claude hosts=zoologist}

  Why: as O4 (not found by the audit; earlier note says deployed 2026-12-01). Check, and if any check fails install as in J12:

  ```sh
  cmp ~/nativelink/action-sandbox.sh "$HOME/mono-re/tools/test-sandbox/linux_remote_action_sandbox.sh" && echo SANDBOX_CURRENT
  grep -c -e '--chdir' ~/nativelink/action-sandbox.sh
  systemctl --user is-active nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  curl --fail "http://<private ip>:9787/sandbox"
  ```

- [ ] Check and install the action sandbox on diziet {#o7 who=claude hosts=diziet}

  Why: as O4, and the `bwrap --chdir` fix is unconfirmed here. Do this after O3 brings the host up. Check, and if any check fails install as in J12:

  ```sh
  cmp ~/nativelink/action-sandbox.sh "$HOME/mono-re/tools/test-sandbox/linux_remote_action_sandbox.sh" && echo SANDBOX_CURRENT
  grep -c -e '--chdir' ~/nativelink/action-sandbox.sh
  systemctl --user is-active nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  curl --fail "http://<private ip>:9787/sandbox"
  ```

- [ ] Move node_exporter to the system unit on empiricist {#o9 who=laptop hosts=empiricist}

  Why: it runs as a user unit `node-exporter.service` instead of the system `prometheus-node-exporter.service` the Ubuntu setup script installs. Disable the user unit first, then run K10 (the commands are in `prometheus/README.md`):

  ```sh
  systemctl --user disable --now node-exporter.service
  sudo bash "$HOME/mono-re/tools/remote-execution/node_exporter/setup-ubuntu.sh" --mode worker
  systemctl is-active prometheus-node-exporter.service
  sudo ss -ltnp 'sport = :9100'
  curl -s 'http://headcrash:9090/api/v1/targets?state=active' | grep -o '"instance":"empiricist"[^}]*"health":"[a-z]*"'
  ```

  Port 9100 must be held by `prometheus-node-exporter`, and the Prometheus `node` target for empiricist must be `up`.

- [ ] Move node_exporter to the system unit on zoologist {#o10 who=laptop hosts=zoologist}

  Why: as O9. Disable the user unit, run K10, verify:

  ```sh
  systemctl --user disable --now node-exporter.service
  sudo bash "$HOME/mono-re/tools/remote-execution/node_exporter/setup-ubuntu.sh" --mode worker
  systemctl is-active prometheus-node-exporter.service
  sudo ss -ltnp 'sport = :9100'
  curl -s 'http://headcrash:9090/api/v1/targets?state=active' | grep -o '"instance":"zoologist"[^}]*"health":"[a-z]*"'
  ```

  Port 9100 must be held by `prometheus-node-exporter`, and the Prometheus `node` target for zoologist must be `up`.

- [ ] Reclaim orphaned worker storage on headcrash {#o11 who=laptop hosts=headcrash}

  Why: the read-only check on 2026-12-09 at 11:38 PST found `/mnt/ssd` 99% full (590G, 7.1G free), with apparently orphaned `content` (82G) and `content.exec` (13G) beside the active `v1.8` store.

  From the laptop, connect to headcrash with a login that can use `sudo`. Confirm the running worker uses `~/nativelink/worker.json5` (inspect its process command line and the unit's `ExecStart`), then check the config and unit files:

  ```sh
  systemctl --user show nativelink-worker.service -p ExecStart
  grep -nE "nativelink-linux-worker|content" ~/nativelink/worker.json5
  systemctl --user cat nativelink-worker.service
  sudo grep -RFn -e /mnt/ssd/nativelink-linux-worker/content /etc/systemd/system /usr/lib/systemd/system ~/.config/systemd/user
  sudo lsof +D /mnt/ssd/nativelink-linux-worker/content
  sudo lsof +D /mnt/ssd/nativelink-linux-worker/content.exec
  ```

  Proceed only after confirming the active config points exclusively at `/mnt/ssd/nativelink-linux-worker/v1.8`, no unit references either old directory, and neither `lsof` scan finds open files. Investigate scan errors rather than treating them as no matches. Then remove only the two old directories with the command below. Verify reclaimed space:

  ```sh
  sudo rm -rf -- /mnt/ssd/nativelink-linux-worker/content /mnt/ssd/nativelink-linux-worker/content.exec
  df -h /mnt/ssd
  ```

- [ ] Investigate hub CAS disk stalls on headcrash {#o12 who=laptop hosts=headcrash}

  Why: the same check identified `nvme1` (Samsung 990 Pro 4TB, ext4 `/mnt/cache`, hub CAS) as saturated during stalls: 190–340 MB/s reads, 200–310 MB/s writes, queue depth about 140 and write latency 45–85 ms, unexpectedly slow despite clean temperatures and SMART.

  Investigate without changing CAS size or worker slots. Compare the selected I/O scheduler (`mq-deadline` versus `none`), filesystem/drive fullness (96% at the check), whether periodic TRIM actually runs, and ext4 journal/commit mount options:

  ```sh
  cat /sys/block/nvme1n1/queue/scheduler
  df -h /mnt/cache
  systemctl status fstrim.timer --no-pager
  sudo journalctl -u fstrim.service -n 30 --no-pager
  findmnt -no SOURCE,FSTYPE,OPTIONS /mnt/cache
  sudo tune2fs -l /dev/nvme1n1
  ```

  Confirm the device with `findmnt` before using `tune2fs` (use the reported ext4 partition if applicable). Record findings, any change made and the reason; these observations do not establish a cause. Verify during comparable load with the command below, comparing throughput, queue depth and write latency against the stall measurements:

  ```sh
  iostat -xz 5 nvme1n1
  ```

- [ ] Investigate swap traffic on the headcrash boot drive {#o13 who=laptop hosts=headcrash}

  Why: `/swap.img` (8G) and `/swap2.img` (24G) on the root-volume boot drive averaged about 9 MB/s out and 5.5 MB/s in (19/13 MB/s during stalls), despite 11–26 GB RAM available; swapping tmpfs pages is an unproven hypothesis.

  Check what is swapped before choosing a change: `vm.swappiness` was 60, and `/tmp` and `/dev/shm` are each 30G tmpfs. Use `smem` if installed, or inspect per-process `VmSwap` below; process totals alone do not identify all swapped tmpfs pages.

  ```sh
  swapon --show
  sysctl vm.swappiness
  sudo grep -H VmSwap /proc/[0-9]*/status
  df -h /tmp /dev/shm
  grep -E "^(MemAvailable|Shmem|SwapTotal|SwapFree):" /proc/meminfo
  ```

  Record the findings and decide whether to lower `vm.swappiness` (for example to 10, persisted in a file under `/etc/sysctl.d/` and applied with `sudo sysctl --system`) and whether swap should remain on the boot drive. Record any change made; do not assume tmpfs is the cause. Verify swap I/O drops under comparable load, using `si`/`so` from the command below (ignore its first, since-boot sample), or the rate of `node_vmstat_pswpout` for headcrash in Prometheus:

  ```sh
  vmstat 5
  ```

  Only if the investigation supports lowering swappiness, apply the chosen value (10 here). This does not relocate or delete swap:

  ```sh
  printf 'vm.swappiness = 10\n' | sudo tee /etc/sysctl.d/90-ci-swappiness.conf
  sudo sysctl --system
  sysctl vm.swappiness
  swapon --show
  ```

- [ ] Remove the leftover setup sudo rule on headcrash {#o8 who=laptop hosts=headcrash}

  Why: the temporary `ci-bootstrap` rule from setup is still present, leaving passwordless root for the login user. After the other headcrash remediation, run L3 in an interactive `ssh -t headcrash` session, then verify:

  ```sh
  ls /etc/sudoers.d
  sudo -l -U bduff
  ```

  `ci-bootstrap` must not be listed and `sudo -l` must show no `NOPASSWD: ALL`.
