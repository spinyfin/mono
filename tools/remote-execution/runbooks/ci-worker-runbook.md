---
title: CI worker host runbook (macOS and Linux)
reconciled: "2026-12-09"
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
hosts:
  gravitas: { class: mac-studio, os: mac, notes: "28 slots, 4 macos-arm64 + 2 bazel-any agents" }
  killingtime: { class: mac-studio, os: mac, notes: "28 slots, 4 macos-arm64 + 2 bazel-any agents" }
  determinist:
    { class: m6-mini, os: mac, notes: "10 slots; CI output bases on /Volumes/build-storage" }
  rascal: { class: m6-mini, os: mac, notes: "10 slots; CI output bases on /Volumes/build-storage" }
  arbitrary:
    { class: m6-mini, os: mac, notes: "10 slots; CI output bases on /Volumes/build-storage" }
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
  diziet: { class: nuc11, os: linux, notes: "Linux worker (2 slots), 1 agent; BIOS 0051" }
  ethicsgradient:
    {
      class: beelink-ser,
      os: linux,
      status: onboarding,
      notes: "4 TB; Linux worker (24 slots) + Buildkite agents + CAS-only big-blob shard (3 TB), no scheduler",
    }
---

# CI worker host runbook (macOS and Linux)

How to bring a new machine into the CI build farm, as a Buildkite agent host, a NativeLink remote-execution worker for the hub on `headcrash`, and a monitored node on the tailnet. It covers both platforms: Apple silicon Macs (Mac minis and Mac Studios) and x86-64 Linux mini PCs on Ubuntu Server. Each section has a macOS part and a Linux part where they differ; per-host values are in tables rather than repeated sections.

Fleet state recorded here was last reconciled on 2026-12-09 against the hosts and against `main`. Where this runbook and a file in the repository disagree, the repository is the reference:

- [`tools/remote-execution/README.md`](../README.md): the hub, routing, versions, patches, volume probe, fseventsd monitoring.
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

| Host          | Model                 | Cores / RAM | Internal disk | `/Volumes/ssd`                | External build disk                        | Worker slots | Store cap | `NL_WORKER_DATA`                                   | Buildkite agents (`macos-arm64` + `bazel-any`) |
| ------------- | --------------------- | ----------- | ------------- | ----------------------------- | ------------------------------------------ | ------------ | --------- | -------------------------------------------------- | ---------------------------------------------- |
| `gravitas`    | Mac17,14 (Mac Studio) | 18 / 64 GB  | 994 GB        | 100 GB quota volume, internal | none                                       | 28           | 40 GB     | `~/nativelink/v1.8`                                | 4 + 2                                          |
| `killingtime` | Mac17,14 (Mac Studio) | 18 / 64 GB  | 994 GB        | 100 GB quota volume, internal | none                                       | 28           | 40 GB     | `~/nativelink/v1.8`                                | 4 + 2                                          |
| `determinist` | Mac18,5 (M6 mini)     | 12 / 16 GB  | 228 GB        | 40 GB quota volume, internal  | `/Volumes/build-storage` (CI output bases) | 10           | 40 GB     | `~/nativelink/v1.8`                                | 2 + 2                                          |
| `rascal`      | Mac18,5 (M6 mini)     | 12 / 16 GB  | 228 GB        | 40 GB quota volume, internal  | `/Volumes/build-storage` (CI output bases) | 10           | 40 GB     | `~/nativelink/v1.8`                                | 2 + 2                                          |
| `arbitrary`   | Mac18,5 (M6 mini)     | 12 / 16 GB  | 228 GB        | 40 GB quota volume, internal  | `/Volumes/build-storage` (CI output bases) | 10           | 40 GB     | `~/nativelink/v1.8`                                | 2 + 2                                          |
| `anaplian`    | Mac16,10 (M4 mini)    | 10 / 16 GB  | 460 GB        | external 4 TB USB SSD         | (the SSD)                                  | 12           | 40 GB     | `~/nativelink/v1.8`                                | 2 + 2                                          |
| `skaffen`     | Mac16,10 (M4 mini)    | 10 / 16 GB  | 460 GB        | external 4 TB USB SSD         | (the SSD)                                  | 12           | 40 GB     | `~/nativelink/v1.8`                                | 2 + 2                                          |
| `zakalwe`     | Mac16,10 (M4 mini)    | 10 / 16 GB  | 228 GB        | external 2 TB SSD             | `/Volumes/ssd/bazel/ci-output-bases`       | 12           | 25 GB     | `~/nativelink-data/v1.8` (to move back to the SSD) | 2 + 2                                          |

Common to every Mac:

| Item              | Value                                                                                                                                                                                                                                                                                                                        |
| ----------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| macOS             | 27.2.1 (26B131). FileVault off, automatic login as `brianduff`. A Mac that ships with something newer stays on it.                                                                                                                                                                                                           |
| Account           | Short name `brianduff`. Worker plist, action wrapper and every launchd job use `/Users/brianduff`.                                                                                                                                                                                                                           |
| Xcode             | `/Applications/Xcode-27.2.0.app` (27B52, selected; `Xcode.app` symlinks to it; pinned by `.ci.bazelrc` `build:ci-darwin --xcode_version=27.2.0.27B52`) and `/Applications/Xcode-26.5.0.app` (17F42).                                                                                                                         |
| Buildkite         | Org `flunge`, Default cluster, one agent token per host. Agent 3.138.x from Homebrew. Two LaunchAgents: `homebrew.mxcl.buildkite-agent@3` (`queue=macos-arm64`) and `homebrew.mxcl.buildkite-agent@3-bazel-any` (`queue=bazel-any`), all tagged `os=darwin,arch=arm64`.                                                      |
| NativeLink worker | `~/nativelink/nativelink`, Developer ID signed (`com.brianduff.nativelink`, team `6ZYE3S7J62`), reporting `nativelink 1.8.6+macos-clonefile.stale-entry.local-network`. Deployed by the gated release pipeline from `release/hosts.json`. Registers with the hub as `rbe.local` on ports 50051 and 50061 over the wired LAN. |
| CI paths          | `/Volumes/ssd/bazel/disk_cache`, `/Volumes/ssd/bazel/repo_cache` (`.ci.bazelrc`), output bases under `/private/var/tmp/bazel_darwin_ci_output_base` (`.ci.darwin.startup.bazelrc`), which must be case-insensitive APFS.                                                                                                     |
| Network           | Wired Ethernet on the hub's LAN (192.168.4.0/22), Wi-Fi off, Homebrew `tailscaled` as a root daemon. CI reaches the hub as `rbe.dubh.org` (its Tailscale address); workers as `rbe.local` (mDNS on the LAN).                                                                                                                 |
| Monitoring        | Beszel agent on the Tailscale address, port 45876 (hub at `https://zakalwe.taildbc1e.ts.net`). node_exporter 9100, volume probe 9111, fseventsd monitor 9112, all on the Tailscale address, scraped by Prometheus on `headcrash`.                                                                                            |
| Signing           | `Apple Distribution: Brian Duff (6ZYE3S7J62)` in the `brianduff` login keychain, for flunge iOS jobs (section M). Expires 2027-02-23.                                                                                                                                                                                        |

### Linux hosts

| Host             | Hardware                                                                                   | Role                                                       | Worker slots               | Store cap               | Worker data                                                                                     | Hub address in worker config | Buildkite agents               |
| ---------------- | ------------------------------------------------------------------------------------------ | ---------------------------------------------------------- | -------------------------- | ----------------------- | ----------------------------------------------------------------------------------------------- | ---------------------------- | ------------------------------ |
| `headcrash`      | Beelink SER (Ryzen AI 9 HX 470, 24 threads, ~61 GiB usable with a 512 MB UMA frame buffer) | Hub (system unit) + Linux worker + Prometheus/Grafana      | 16                         | 150 GB                  | `/mnt/ssd/nativelink-linux-worker/v1.8`                                                         | `127.0.0.1`                  | `headcrash-1`, `headcrash-2`   |
| `empiricist`     | Beelink SER (AMD), 57 GiB                                                                  | Linux worker + agents                                      | 20                         | 150 GB                  | `~/nativelink/worker-v1.8`                                                                      | `rbe.local`                  | `empiricist-1`, `empiricist-2` |
| `zoologist`      | Intel NUC11PAHi5, 14 GiB                                                                   | Linux worker + agent                                       | 3                          | 150 GB                  | `~/nativelink/worker-v1.8`                                                                      | `rbe.local`                  | `zoologist-1`                  |
| `diziet`         | Intel NUC11PAHi5                                                                           | Linux worker + agent                                       | 2                          | 150 GB                  | `~/nativelink/worker-v1.8`                                                                      | `rbe.local`                  | `diziet-1`                     |
| `ethicsgradient` | Beelink SER (AMD), 4 TB                                                                    | Linux worker + agents + CAS-only shard (hub depends on it) | 24 (J14 36G/40G exception) | 150 GB worker; 3 TB CAS | worker `/mnt/ssd/nativelink-linux-worker/v1.8`; CAS `/mnt/ssd/nativelink-cas/v1.8` (port 50051) | `rbe.local`                  | to be set (I table)            |

Common to every Linux host:

| Item              | Value                                                                                                                                                                                                                                       |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| OS                | Ubuntu Server 26.04 LTS, no desktop, `America/Los_Angeles`, `LANG=en_US.UTF-8`.                                                                                                                                                             |
| Account           | `bduff` (login user, owns the NativeLink worker as a systemd **user** unit with lingering enabled). Buildkite runs as `buildkite-agent` (system unit).                                                                                      |
| Firmware          | AC power restore set to **Power On** (not Last State); no BMC, so this can only be set at the machine.                                                                                                                                      |
| Buildkite         | Agent 3.127.1 from apt, held. `queue=bazel-any,os=linux,arch=amd64`. Hook `/etc/buildkite-agent/hooks/environment` exports `CI_BAZEL_REMOTE_EXECUTOR="grpc://rbe.local:50051"`.                                                             |
| NativeLink worker | `~/nativelink/nativelink`, `nativelink 1.8.6+stale-entry`, user unit `nativelink-worker.service` plus a `90-release.conf` drop-in written by the release pipeline. Every action runs through `~/nativelink/action-sandbox.sh` (bubblewrap). |
| CI paths          | `/mnt/ssd/bazel/{output_base,disk_cache,repo_cache}` (`.ci.linux.startup.bazelrc`, `.ci.bazelrc`), on an ext4 filesystem mounted `nofail`.                                                                                                  |
| Monitoring        | Beszel agent (system unit) on the Tailscale address, port 45876. node_exporter on the Tailscale address, port 9100.                                                                                                                         |

---

## A. At the machine

- [ ] Prepare the laptop and the existing fleet access {#a0 who=laptop}

  On the laptop, have Homebrew, `ssh`, `ssh-copy-id`, `gh`, the Buildkite CLI `bk`, `jq`, Python 3, and Bazel available. Sign in to GitHub and Buildkite with access to the mono pipeline, artifacts, agent tokens and secrets. Keep a main checkout of mono on the laptop. The public HTTPS bootstrap checkout needs no host GitHub credential. The hub must already serve `rbe.local` on the wired LAN and `rbe.dubh.org` on the tailnet; this is worker onboarding, not hub creation.

  ```sh
  for tool in ssh ssh-copy-id gh bk jq python3 bazel; do command -v "$tool" || exit 1; done
  test -f ~/.ssh/home_id_ed25519 && test -f ~/.ssh/home_id_ed25519.pub
  ssh-add ~/.ssh/home_id_ed25519
  gh auth status
  bk api /organizations/flunge | jq '{slug, name}'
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

- [ ] Set power-on after AC loss {#a8 who=at-mac hosts=linux}

  The setting cannot be read or changed from the OS and no host has a management controller; after the 2026-08-23 power cut the Linux hosts stayed off for ten days because of it. Choose **Power On** (or **S0 State**), never **Last State**.

  | Board                                                     | Key at power-on | Menu path                                                                                                                                                                                                                                                                                                             |
  | --------------------------------------------------------- | --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
  | Beelink SER (`headcrash`, `empiricist`, `ethicsgradient`) | `Del` or `F7`   | **Restore on AC Power Loss** (older firmware: **State After G3**), under Advanced › ACPI Settings or Chipset › PCH/SoC Power Management, depending on generation → **Power On**. If the option is not shown, try `Ctrl+F1` on the setup screen to reveal advanced options (guess: not yet confirmed on this firmware) |
  | Intel NUC11 (`diziet`, `zoologist`)                       | `F2`            | Power › Secondary Power Settings (scroll down) › **After Power Failure** → **Power On**, `F10` to save                                                                                                                                                                                                                |

  Set on zoologist and diziet on 2026-12-07. Not yet confirmed on headcrash or empiricist: the option was not found on headcrash's newer firmware.

- [ ] Shrink the integrated GPU's reserved memory (AMD Beelink only) {#a9 who=at-mac hosts=beelink-ser}

  The Beelink SER ships reserving 32 GB of RAM for the iGPU, which a headless server never uses. Advanced › AMD CBS › NBIO Common Options › GFX Configuration › **UMA Frame Buffer Size** → 512M (anything from 512M to 2G is fine). On headcrash this raised usable memory from about 30 to about 61 GiB (2026-12-08); the memory budgets in J and the repo's `memory.conf` assume it. On empiricist it would recover a few GiB more and has not been done. While in setup, check that Secure Boot does not block the install (guess: may need to be off on a new Beelink; diziet and zoologist boot with it on).

- [ ] Install Ubuntu Server 26.04 LTS {#a10 who=at-mac hosts=linux}

  No desktop, tick **Install OpenSSH server**, choose server name `<host>` and account `bduff` (with sudo), and use LVM on the boot disk. Install wired on the built-in port if possible. If installation used Wi-Fi or a removable network adapter, complete A13 at the console before leaving the machine. The worker and Buildkite agents in sections I and J must never run over Wi-Fi.

- [ ] Enable Linux mDNS before SSH setup {#a12 who=at-mac hosts=linux}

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

- [ ] Give the built-in network port an IPv4 address {#c12 who=at-mac hosts=linux}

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

- [ ] Note the second disk {#a11 who=at-mac hosts=linux}

  If the machine has a second NVMe/SATA SSD, it becomes `/mnt/ssd` (F6). Do not use a USB disk for anything the worker or the hub writes.

- [ ] Establish wired Ethernet before handing off the console {#a13 who=at-mac hosts=linux}

  Connect the built-in Ethernet port to the hub's LAN. If the installer used Wi-Fi or a USB adapter, complete C12 at the console, confirm the route below, run C20 to remove the installer's Wi-Fi entry, then disconnect Wi-Fi/the temporary adapter and repeat A12's laptop resolution check. Do not unplug the only working connection while depending on SSH to fix it. C11 later verifies this setup remotely.

  ```sh
  ip -br link
  ip -4 route show default
  ip -br -4 addr
  ```

  The default route must use wired Ethernet, with a `192.168.4.x/22` address on the hub's LAN, before B and before any I/J services start.

- [ ] Remove the installer's Wi-Fi configuration {#c20 who=at-mac hosts=linux}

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

- [ ] Join the tailnet at the console, if the laptop will be remote {#a14 who=at-mac hosts=linux}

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

- [ ] Add the host to your SSH config {#b6 who=laptop hosts=linux}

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

- [ ] Install your public key {#b2 who=laptop}

  Requires B1 (macOS) or B6 (Linux): the managed `ci-<host>` entry that names the host, the account and the key. Answer `yes` to the host key question, then type the account password once.

  ```sh
  ssh-copy-id -i ~/.ssh/home_id_ed25519.pub <host>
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

- [ ] Record the firmware version {#a7 who=claude hosts=linux}

  After B4, record the firmware from the installed OS:

  ```sh
  cat /sys/class/dmi/id/product_name /sys/class/dmi/id/bios_version
  ```

  Boards of one model should ideally run one BIOS, but no update is required for this runbook: zoologist runs `PATGL357.0058` and diziet `PATGL357.0051` (its power setting is reachable on 0051, further down the same page). headcrash runs `GPT.4xx.SERM2.V105`, empiricist `HPT.2xx.SERMP.V035`.

- [ ] Record what the machine is {#c11 who=claude hosts=linux}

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

- [ ] Update and install the base packages {#c13 who=claude hosts=linux}

  ```sh
  sudo apt-get update && sudo DEBIAN_FRONTEND=noninteractive apt-get -y full-upgrade
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y \
    build-essential git perl python3 unzip zip jq curl ca-certificates gnupg patch coreutils \
    pkg-config libssl-dev tmux bubblewrap netcat-openbsd \
    avahi-daemon libnss-mdns ufw htop smartmontools nvme-cli
  ```

  `bubblewrap` is required by the worker's action sandbox. `tmux` is on headcrash only today; install it everywhere so a test that needs it does not fail on one worker.

- [ ] Hostname, time zone and locale {#c14 who=claude hosts=linux}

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

- [ ] Answer as `<host>.local` on IPv4 only {#c17 who=claude hosts=linux}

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

- [ ] Firewall {#c18 who=claude hosts=linux}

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

- [ ] Swap {#c19 who=claude hosts=linux}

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

- [ ] Install buildkite-agent 3.127.1 and hold it {#i8 who=claude hosts=linux}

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

- [ ] Allow unprivileged user namespaces {#d6 who=claude hosts=linux}

  Ubuntu blocks them through AppArmor; without them Bazel's `linux-sandbox` is silently never registered on the agent, and the worker's bubblewrap sandbox cannot start. Check as the agent user and as `bduff`.

  ```sh
  echo 'kernel.apparmor_restrict_unprivileged_userns = 0' | sudo tee /etc/sysctl.d/60-bazel-linux-sandbox.conf
  sudo sysctl --system >/dev/null
  unshare -Urm true && echo BDUFF_SANDBOX_OK
  sudo -u buildkite-agent -H unshare -Urm true && echo AGENT_SANDBOX_OK
  ```

- [ ] Install bazelisk as `bazel`, and the tools release jobs call {#d7 who=claude hosts=linux}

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

- [ ] Prepare the Linux checkout and disk tools {#d9 who=claude hosts=linux}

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

  A14 already does this at the console when the laptop is remote; this step then only confirms it. It needs the setup sudo rule from B4, which is why a remote laptop must use A14 first.

  ```sh
  command -v tailscale >/dev/null || { curl -fsSL https://tailscale.com/install.sh -o /tmp/tailscale-install.sh && sh /tmp/tailscale-install.sh; }
  tailscale version
  systemctl is-active tailscaled
  ```

- [ ] Join the tailnet {#e6 who=browser hosts=linux}

  Run on the host, then approve the printed URL in the laptop browser. Repeating with the same options retains the joined node (A14 may already have joined it). With the laptop on the same tailnet, MagicDNS resolves the bare name `<host>`, so L4 can drop the `HostName` line from the managed SSH entry.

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

- [ ] Check that the hub answers over Tailscale and on the LAN {#e7 who=claude hosts=linux}

  CI on this host reaches the hub as `rbe.dubh.org` (DNS A record for headcrash's Tailscale address, 100.125.86.125); the worker reaches it as `rbe.local`, published by headcrash's `rbe-alias.service`. If `rbe.local` does not resolve, the host is not on the hub's LAN.

  ```sh
  getent ahostsv4 rbe.dubh.org | head -1
  curl -s --max-time 10 -o /dev/null -w 'tailnet %{http_code}\n' http://rbe.dubh.org:50051/status
  getent ahostsv4 rbe.local | head -1; nc -z -w 5 rbe.local 50061 && echo WORKER_PORT_OK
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

- [ ] `/mnt/ssd` for the agent's Bazel directories {#f6 who=claude hosts=linux}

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

- [ ] A directory for the worker's store {#f7 who=claude hosts=linux}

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

- [ ] Move the Buildkite agent's cache off `/` {#f8 who=claude hosts=linux}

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

- [ ] Generate the agent's key {#h5 who=claude hosts=linux}

  As `buildkite-agent` (created by I8, now in section D):

  ```sh
  sudo -u buildkite-agent -H bash -c 'mkdir -p -m 700 ~/.ssh && { test -f ~/.ssh/id_ed25519 || ssh-keygen -q -t ed25519 -N "" -C "buildkite-agent@<host>" -f ~/.ssh/id_ed25519; } && ssh-keyscan -t ed25519 github.com >> ~/.ssh/known_hosts 2>/dev/null; cat ~/.ssh/id_ed25519.pub'
  ```

- [ ] Add it to your GitHub account {#h6 who=laptop hosts=linux}

  From the laptop with GitHub key-management access, add the H5 public key if it is not already registered. Repeating with the same key makes no change.

  ```sh
  ssh <host> 'sudo cat /var/lib/buildkite-agent/.ssh/id_ed25519.pub' > /tmp/ci-agent-key.pub
  KEY=$(awk '{print $2}' /tmp/ci-agent-key.pub)
  gh api --paginate /user/keys --jq '.[].key' | awk '{print $2}' | grep -qxF "$KEY" || gh ssh-key add /tmp/ci-agent-key.pub --title '<host> buildkite-agent'
  ssh-keygen -lf /tmp/ci-agent-key.pub
  ```

- [ ] Verify {#h7 who=claude hosts=linux}

  ```sh
  sudo -u buildkite-agent -H git ls-remote git@github.com:spinyfin/mono.git HEAD
  ```

- [ ] Sign `gh` in as the agent user {#h8 who=laptop hosts=linux}

  From the laptop, sign in as the agent only if it has no valid login. Linux stores the token in the agent's home; it does not need a GUI keychain.

  ```sh
  ssh -t <host> 'sudo -u buildkite-agent -H gh auth status || sudo -u buildkite-agent -H gh auth login -h github.com -p ssh --skip-ssh-key -w'
  ssh <host> 'sudo -u buildkite-agent -H gh auth status'
  ```

## I. Buildkite agents

Agent tokens: one per host in the `flunge` org's Default cluster, described `<host> (Mac OS)` on a Mac or `<host> (Linux)` on Linux. I1 and I9 mint the token with `bk api` and write it straight to the host without displaying it. Never paste a token into a document or a ticket.

| Host type    | `macos-arm64` agents       | `bazel-any` agents                        | Notes                                                          |
| ------------ | -------------------------- | ----------------------------------------- | -------------------------------------------------------------- |
| Mac mini     | 2 (`<host>-1`, `<host>-2`) | 2 (`<host>-1-any`, `<host>-2-any`)        |                                                                |
| Mac Studio   | 4 (`spawn=4`)              | 2                                         | Raised on 2026-12-03: `macos-arm64` jobs waited 20 min at p95. |
| Linux worker | n/a                        | 1–2 (`<host>-1`, `<host>-2`), size by RAM | `os=linux,arch=amd64`                                          |

Start every new host's `bazel-any` agents on `queue=bazel-any-test`, smoke-test, then go live.

### macOS

- [ ] Create an agent token for `<host>` {#i1 who=claude hosts=mac}

  From the laptop, mint a Default-cluster token described `<host> (Mac OS)` and write it straight to the host. If the staging file is already present, print its length and skip. If I2 has already consumed it into the agent config, skip rather than minting a second token. The Agents › Default cluster › Agent Tokens UI is a fallback only when `bk` cannot create a token; pipe that value the same way and never print it. Repeating this replaces only the staging file. I2 consumes it.

  ```sh
  # Laptop
  HOST='<host>'
  CLUSTER=$(bk api /organizations/flunge/clusters | jq -r '.[] | select(.name=="Default") | .id')
  test -n "$CLUSTER"
  if ssh "$HOST" 'test -s ~/.buildkite-agent-token'; then
    ssh "$HOST" 'wc -c < ~/.buildkite-agent-token'
  elif ssh "$HOST" 'test -s /opt/homebrew/etc/buildkite-agent/buildkite-agent.cfg'; then
    echo 'I1 already consumed; I2 will reuse the existing config token'
  else
    bk api -X POST "/organizations/flunge/clusters/${CLUSTER}/tokens" \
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

- [ ] Create an agent token {#i9 who=claude hosts=linux}

  From the laptop, mint a Default-cluster token described `<host> (Linux)` and write it straight to the host. If the staging file is already present, print its length and skip. If I10 has already consumed it into the agent config, skip rather than minting a second token. The Agents › Default cluster › Agent Tokens UI is a fallback only when `bk` cannot create a token; pipe that value the same way and never print it. Repeating this replaces only the staging file. I10 consumes it.

  ```sh
  # Laptop
  HOST='<host>'
  CLUSTER=$(bk api /organizations/flunge/clusters | jq -r '.[] | select(.name=="Default") | .id')
  test -n "$CLUSTER"
  if ssh "$HOST" 'test -s ~/.buildkite-agent-token'; then
    ssh "$HOST" 'wc -c < ~/.buildkite-agent-token'
  elif ssh "$HOST" 'sudo test -s /etc/buildkite-agent/buildkite-agent.cfg'; then
    echo 'I9 already consumed; I10 will reuse the existing config token'
  else
    bk api -X POST "/organizations/flunge/clusters/${CLUSTER}/tokens" \
      -d "{\"description\":\"${HOST} (Linux)\"}" \
      | jq -er '.token' \
      | ssh "$HOST" 'umask 077; cat > ~/.buildkite-agent-token; test -s ~/.buildkite-agent-token && wc -c < ~/.buildkite-agent-token'
  fi
  ```

- [ ] Write the agent config and environment hook {#i10 who=laptop hosts=linux}

  Replace `<agent-count>` with 1 or 2 from the I table, sized by RAM (a rustc can peak at 2–3 GB). On a host that also runs a worker, `ethicsgradient` (60 GB) runs `spawn=4` with the agent cgroup capped at `16G`/`20G`, while `headcrash` runs `spawn=2` because it also hosts the hub. `priority=10` gives Linux agents higher priority than Mac agents (which stay at the default) so Buildkite hands `bazel-any` jobs to Linux first and only spills to Macs when every Linux agent is busy.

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

- [ ] Limit the agent's resources on a host that also runs a worker {#i11 who=claude hosts=linux}

  Choose absolute limits so agent + worker + OS fit in RAM (headcrash uses 16G/20G; do not copy those limits to a NUC). The following writes only the coordinator drop-in, including commented or missing settings, without editing the repository template.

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

The Linux gated release also carries the separate hub artifact `1.8.6+compressed-restart.duration-buckets.zstd-at-rest.size-partitioning`. It ships inert until the repo owner follows the [hub release procedure](../nativelink/release/README.md#hub-zstd-cas-rollout) after reviewing the gated release's tests, during a quiet maintenance window. The worker approval does not install or restart the hub. Repository validation does not run a release or contact hosts.

The hub routes digests below 1 MiB to a 300 GB small CAS and all others to a large CAS, both zstd over filesystem with compressed passthrough. New `cas-zstd-small-{content,tmp,stage}-v1` and `cas-zstd-large-{content,tmp,stage}-v1` directories on `/mnt/cache` start cold. Keep the previous unpartitioned zstd and raw directories untouched. AC grows from 5 GB to 20 GB at the same path. Client/worker compression flags and slots stay unchanged.

Set `NL_HUB_CAS_LARGE_MAX_BYTES` only after the owner measures free space and retained allocations. The previous combined CAS/AC budget permits at most 3,419,977,866,444 bytes large + 300 GB small + 20 GB AC, before reserves. `hosts.json` also reserves 150 GB for headcrash's worker on `/mnt/ssd`; check actual filesystem identity before deciding whether it shares capacity. Retained namespaces, other consumers, at least 4 GiB staged compressed uploads across the two leaves, additional temporary writes and 5% free space must fit too. The release README gives the inequality and measurement commands; caps are not live headroom measurements. Insufficient room requires postponing installation or more storage, not deleting rollback data during deployment.

Expect input reuploads, completeness-checking misses, more execution and slower early builds as both partitions warm. Do not clear local Bazel or worker caches. First rollout must measure small-blob survival for at least 24 hours, AC hit rate, and hub CPU against the #2641-only build under a comparable workload. Byte-for-byte tests prove passthrough correctness but not these production outcomes. The exporter scans/watches both partitions; aggregate logical insert/eviction bytes are not physical compressed disk use.

Rollback stops the hub and restores its saved binary, config, `hub.env`, and exporter together, selecting the previous unpartitioned zstd (or older raw) directories. Retain the new partitions while investigating rollback. Only the repo owner deletes retired directories by hand, later, after warm-build, retention, hit-rate, CPU and disk checks justify retiring rollback and no process references the old paths. No release script removes hub data.

Workers are deployed and upgraded by the gated release pipeline (`tools/remote-execution/nativelink/release/README.md`): main builds the patched 1.8.6 worker for `darwin-arm64` and `linux-x86_64`, signs the Mac binary with the Developer ID identity, and a Buildkite block ("Roll out NativeLink <version>?") deploys it to every host in `release/hosts.json` from the `nativelink-publisher` account on headcrash. The rollout requires every inventoried host to be reachable, to match its declared settings, and to be registered with the scheduler before it drains anything. So a new host is first installed by hand from a release artifact (J1–J7 on a Mac, J10–J16 on Linux), then added to `hosts.json` (J8, J17) so later releases cover it. Never restart the hub for this: a restart fails every build in flight. The first signed fleet rollout completed on all twelve hosts on 2026-12-08.

Slots: start at the value for the host's class and raise only after a day of real traffic on the Workers dashboard (throughput still rising at full load, nothing failing). A changed plist takes effect only after `launchctl bootout` + `bootstrap`; a kickstart keeps the old values. After the host is in `hosts.json`, change slots only through `hosts.json` and the gated rollout.

| Host class                | Starting slots                                                                                     | Store cap                           | Notes                                                                                         |
| ------------------------- | -------------------------------------------------------------------------------------------------- | ----------------------------------- | --------------------------------------------------------------------------------------------- |
| 10-core M4 mini, 16 GB    | 12                                                                                                 | 40 GB (25 GB on a full 228 GB disk) |                                                                                               |
| 12-core M6 mini, 16 GB    | 10                                                                                                 | 40 GB                               | determinist was cut from 18 on 2026-12-02                                                     |
| 18-core Mac Studio, 64 GB | 22, then 28                                                                                        | 40 GB                               | cores are the limit, not memory                                                               |
| Linux                     | by RAM: reserve 3 GiB OS + 2 GiB/agent (+ 8 GiB on headcrash), then 1 slot per 2 GiB (matches J14) | 150 GB                              | headcrash 16, empiricist 20, zoologist 3, diziet 2, ethicsgradient 24 (J14 36G/40G exception) |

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

  Expect `nativelink 1.8.6+macos-clonefile.stale-entry.local-network`, `Identifier=com.brianduff.nativelink`, `TeamIdentifier=6ZYE3S7J62`. The installer refuses a loaded LaunchAgent and leaves the previous binary on any verification failure.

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

- [ ] Fetch the Linux worker binary {#j11 who=laptop hosts=linux}

  On the laptop, download `linux-x86_64.tar.gz` and its `.sha256` from an approved release build's Artifacts tab into `~/Downloads/nativelink-release`. It must be the Ubuntu 26.04 x86_64 build; the upstream musl binary cannot resolve `.local` names. This uses laptop Buildkite credentials, not a missing CLI/token on the new host.

  ```sh
  ssh <host> 'mkdir -p ~/nativelink-download ~/nativelink'
  scp ~/Downloads/nativelink-release/linux-x86_64.tar.gz ~/Downloads/nativelink-release/linux-x86_64.tar.gz.sha256 <host>:nativelink-download/
  ssh <host> 'cd ~/nativelink-download && sha256sum -c linux-x86_64.tar.gz.sha256 && python3 ~/mono-re/tools/remote-execution/nativelink/release/bundle.py unpack linux-x86_64.tar.gz "$(cut -d " " -f1 linux-x86_64.tar.gz.sha256)" ~/nativelink-stage'
  ssh <host> 'install -m 755 ~/nativelink-stage/nativelink ~/nativelink/nativelink && ~/nativelink/nativelink --version'
  ```

  Expect `nativelink 1.8.6+stale-entry`. Repeating the same bootstrap release is safe while the worker is stopped. Once inventoried, use N1 instead of copying a binary.

- [ ] Write `worker.json5` for this host {#j13 who=claude hosts=linux}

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

- [ ] Install the action sandbox and its sync units {#j12 who=claude hosts=linux}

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

- [ ] Install the user unit and a memory cap {#j14 who=claude hosts=linux}

  Copy `nativelink/headcrash-worker/nativelink-worker.service` and the `60-v1.8.conf` drop-in from `$HOME/mono-re`, then compute and write `memory.conf` using the single per-slot rule so a burst of compiles is killed inside the worker's cgroup instead of the agent or OS:

  - `MemoryHigh = 2 * slots` GiB
  - `MemoryMax = MemoryHigh + min(4, max(2, slots // 4))` GiB
  - `OOMScoreAdjust = 300`
  - RAM guard: `MemoryMax <= total_ram_gib - (3 + 2 * agents + (8 if host == 'headcrash' else 0))` (for example, `headcrash` at 16 slots on ~61 GiB with 2 agents gets `32G`/`36G`, `empiricist` at 20 slots on 57 GiB gets `40G`/`44G`, and `zoologist` at 3 slots on 14 GiB gets `6G`/`8G`).

  `ethicsgradient` departs from the per-slot rule on purpose. At 24 slots the rule gives `48G`/`52G`, which fails the RAM guard on its ~60 GiB with 4 agents (budget 49). The repo owner decided on 2026-12-09 to raise it from 20 to 24 slots and keep the limits that were in place at 20 slots: `MemoryHigh=36G`, `MemoryMax=40G`. Measurement over about 80 minutes, including a burst with all 20 slots busy, showed whole-host RAM used p95 26 GB and max 43 GB, with the worker at its 36G soft limit but mostly reclaimable file cache, no OOM kills and negligible memory stalls. Run J14 there with `SLOTS=24 MEMORY_HIGH_GIB=36 MEMORY_MAX_GIB=40`; the RAM guard still applies to the override (40 <= 60 - (3 + 2 \* 4) = 49). Re-measure after a full day of CI at 24 slots and again after the host moves to the 10G switch, then revisit these values. The Buildkite agents' `16G`/`20G` cap is unchanged.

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

- [ ] Add the host to every Linux agent's sandbox map, then start the worker {#j15 who=laptop hosts=linux}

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
  journalctl --user -u nativelink-worker -n 20 --no-pager | grep 'Worker registered with scheduler'
  ```

- [ ] Gate: run the per-worker sandbox gate {#j16 who=laptop hosts=linux}

  From the laptop, run the gate using D9's Linux main checkout and D7's Bazel on the new host. Run as `buildkite-agent`, whose SSD paths and GitHub credentials are ready. This preserves `OSFamily=linux` and adds the worker selector; it never disables Bazel caches.

  ```sh
  ssh -t <host> 'sudo -u buildkite-agent -H bash -c '\''cd /var/lib/buildkite-agent/mono-gate && bazel --bazelrc=.ci.bazelrc test --config=ci-linux --config=ci-remote-linux --remote_executor=grpc://rbe.local:50051 --remote_cache=grpc://rbe.local:50051 --remote_default_exec_properties=worker-host=<host> //tools/test-sandbox/...'\'''
  ```

  D9 prepares this separate agent-owned checkout because Ubuntu may deny traversal of bduff's home. Expect the sandbox guards and network opt-in tests to pass. Read the execution summary: remote execution is live evidence; a cached result remains valid but does not prove a new execution. J12's sandbox self-test and J15's reporter/registration checks remain required. Do not bypass a cache to manufacture evidence.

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
  CLUSTER=$(bk api /organizations/flunge/clusters | jq -r '.[] | select(.name=="Default") | .id')
  SECRET=$(bk api "/organizations/flunge/clusters/${CLUSTER}/secrets" | jq -er '.[] | select(.key=="NATIVELINK_DEPLOY_KNOWN_HOSTS") | .id')
  test -n "$CLUSTER" && test -n "$SECRET"
  BEFORE=$(bk api "/organizations/flunge/clusters/${CLUSTER}/secrets/${SECRET}" | jq -er '.updated_at')
  PAYLOAD=$(python3 -c 'import json,pathlib,sys; print(json.dumps({"value": pathlib.Path(sys.argv[1]).read_text()}))' "$WORKDIR/known_hosts")
  bk api -X PUT "/organizations/flunge/clusters/${CLUSTER}/secrets/${SECRET}/value" -d "$PAYLOAD" >/dev/null
  AFTER=$(bk api "/organizations/flunge/clusters/${CLUSTER}/secrets/${SECRET}" | jq -er '.updated_at')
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

- [ ] Install the Beszel agent {#k8 who=claude hosts=linux}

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

- [ ] Add the host to Beszel {#k9 who=browser hosts=linux}

  [zakalwe.taildbc1e.ts.net](https://zakalwe.taildbc1e.ts.net) › Add System, Name `<host>`, Host `<host>`, Port 45876.

- [ ] Install node_exporter {#k10 who=claude hosts=linux}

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

- [ ] Add the host to `release/hosts.json` and raise `NL_HEALTH_EXPECTED_WORKERS` {#j17 who=laptop hosts=linux}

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

- [ ] Authorize the deploy key and pin the host keys {#j19 who=claude hosts=linux}

  From the laptop, authorize the existing deploy public key on this host (the public half of `NATIVELINK_DEPLOY_SSH_KEY` from the credential store; never generate a replacement). Then rebuild `NATIVELINK_DEPLOY_KNOWN_HOSTS` from each inventoried host's own `/etc/ssh/ssh_host_ed25519_key.pub` over the already-trusted B3 SSH session, including this host. Cross-check fingerprints, validate every entry with strict host-key checking and the deploy private key, upload with `bk api`, and confirm `updated_at` changed. Stop if any key cannot be verified. Do not use `ssh-keyscan` as the trust root. Every inventoried host must answer SSH.

  ```sh
  # Laptop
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
  CLUSTER=$(bk api /organizations/flunge/clusters | jq -r '.[] | select(.name=="Default") | .id')
  SECRET=$(bk api "/organizations/flunge/clusters/${CLUSTER}/secrets" | jq -er '.[] | select(.key=="NATIVELINK_DEPLOY_KNOWN_HOSTS") | .id')
  test -n "$CLUSTER" && test -n "$SECRET"
  BEFORE=$(bk api "/organizations/flunge/clusters/${CLUSTER}/secrets/${SECRET}" | jq -er '.updated_at')
  PAYLOAD=$(python3 -c 'import json,pathlib,sys; print(json.dumps({"value": pathlib.Path(sys.argv[1]).read_text()}))' "$WORKDIR/known_hosts")
  bk api -X PUT "/organizations/flunge/clusters/${CLUSTER}/secrets/${SECRET}/value" -d "$PAYLOAD" >/dev/null
  AFTER=$(bk api "/organizations/flunge/clusters/${CLUSTER}/secrets/${SECRET}" | jq -er '.updated_at')
  echo "updated_at $BEFORE -> $AFTER"
  test "$AFTER" != "$BEFORE"
  ```

- [ ] Add the host to Prometheus {#k11 who=laptop hosts=linux}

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

- [ ] Confirm the Prometheus target is up {#k12 who=claude hosts=linux}

  After the inventory/Prometheus PR from K11 merges and Buildkite publishes `prometheus.yml`, query Prometheus on headcrash for this host; the `node` target must show `up`. The host also appears on the NativeLink Workers dashboard in Grafana (`http://headcrash:3000`).

  ```sh
  # Laptop
  ssh headcrash "curl -fsS 'http://127.0.0.1:9090/api/v1/targets?state=active'" \
    | jq -er --arg host '<host>' '.data.activeTargets[] | select(.labels.instance == $host and .labels.job == "node") | [.labels.job, .scrapeUrl, .health] | @tsv' \
    | tee /dev/stderr \
    | grep -q $'\tup$'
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

- [ ] Start at boot and smoke-test {#i12 who=laptop hosts=linux}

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

- [ ] Go live {#i13 who=claude hosts=linux}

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

- [ ] Reboot and check that everything comes back unattended {#l5 who=claude hosts=linux}

  When the agents are idle, initiate the restart from the laptop (SSH may disconnect). Wait for the machine to return, then run the checks:

  ```sh
  ssh <host> 'sudo shutdown -r now'
  ```

  ```sh
  ssh <host> 'export XDG_RUNTIME_DIR=/run/user/$(id -u); uptime; findmnt -no SOURCE,FSTYPE /mnt/ssd; systemctl is-active buildkite-agent beszel-agent tailscaled ufw prometheus-node-exporter | tr "\n" " "; systemctl --user is-active nativelink-worker nativelink-sandbox-status | tr "\n" " "; loginctl show-user bduff -p Linger; systemctl --failed --no-legend | wc -l'
  bk agent list --per-page 100 | jq -r '.[] | select(.name|startswith("<host>")) | [.name,.connection_state] | @tsv'
  ```

  Expect everything active with nobody logged in, `Linger=yes`, no failed units, and every agent connected.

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

- [ ] Remove the setup sudo rule {#l3 who=claude}

  (As of 2026-12-09 headcrash still has its `ci-bootstrap` rule.)

  ```sh
  sudo rm -f /etc/sudoers.d/ci-bootstrap
  sudo -k; sudo -n true 2>/dev/null || echo "sudo asks for a password again"
  ```

  If `sudo -n true` still succeeds, inspect the remaining sudo rules interactively; do not tick this step while another unrestricted setup grant remains.

- [ ] Point SSH at the Tailscale name {#l4 who=laptop}

  After E has joined the tailnet and the reboot check (L1 or L5) passed, update the managed entry from B1 or B6 on the laptop. With the laptop on the same tailnet, MagicDNS resolves the bare name `<host>`, so the default (`MODE='magicdns'`) removes the `HostName` line and the entry's `Host <host>` name does the work. Use `MODE='fqdn'` only if the bare name does not resolve; it sets `HostName <host>.taildbc1e.ts.net`. Either way only this host's entry changes and a repeat run gives the same file. Verify the effective name and connectivity before considering the switch complete.

  ```sh
  HOST='<host>' MODE='magicdns' python3 - <<'PY'
  import os, re
  from pathlib import Path
  host, mode = os.environ['HOST'], os.environ['MODE']
  assert mode in ('magicdns', 'fqdn')
  p = Path.home() / '.ssh/config.d' / ('ci-' + host)
  text = p.read_text()
  assert text.startswith('Host ' + host + '\n'), 'Expected the managed entry from B1 or B6'
  text = re.sub(r'(?mi)^\s*#?\s*HostName\s+.*\n', '', text)
  if mode == 'fqdn':
      text = text.replace('Host ' + host + '\n', 'Host ' + host + '\n  HostName ' + host + '.taildbc1e.ts.net\n', 1)
  p.write_text(text)
  print(text)
  PY
  ssh -G <host> | grep '^hostname '
  ssh -o BatchMode=yes <host> hostname
  ```

## N. Keeping hosts current

These are ongoing maintenance procedures rather than per-host onboarding steps (so they are not tickable and do not count toward onboarding completion). After L3, root changes require a human over `ssh -t`. For agent-run maintenance, first repeat B3/B4 and finish with L3; the initial setup sudo grant is no longer present.

### N1. Upgrade workers only through the release pipeline

Merge to main, inspect the "NativeLink release" build, and unblock **Roll out NativeLink <version>?**. Never copy a binary into `~/nativelink/nativelink` by hand on a host that is in `hosts.json`. The next approved release also installs the bounded worker log (`com.brianduff.nativelink-log`, 32 MiB × 8) on every Mac.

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

### N9. CAS-server role on ethicsgradient

`ethicsgradient` also runs a CAS-only NativeLink for the hub's remote big-blob shard. It has no scheduler, worker API, action cache or execution service. Its declaration is the `cas_servers` entry in `tools/remote-execution/nativelink/release/hosts.json`, separate from the host's worker entry. The hub reaches it over the same 10GbE LAN as headcrash:

| Field       | Value                          |
| ----------- | ------------------------------ |
| `host`      | `ethicsgradient`               |
| `data`      | `/mnt/ssd/nativelink-cas/v1.8` |
| `max_bytes` | 3,000,000,000,000 (3.0 TB)     |
| `port`      | 50051                          |

The role uses the hub-patched binary (`hub/nativelink` in the Linux release bundle), config `~/nativelink-cas/cas.json5`, and unit `~/.config/systemd/user/nativelink-cas.service`. The renderer sets the unit's `MemoryHigh` to 4G and `MemoryMax` to 6G. The worker stays `~/nativelink/nativelink` and `nativelink-worker.service`. Neither unit restarts the other: an ordinary N1 worker rollout never changes this role, and a CAS change uses the explicit `deploy-cas` command below.

#### Disk budget and first-time setup

Measured 2026-12-10: `/mnt/ssd` is a 4 TB Samsung 990 PRO with a 3.6 TB filesystem and 184 GB used — worker CAS/work 141 GB (capped at 150 GB), bazel 31 GB, Buildkite 14 GB. The 3.0 TB CAS cap leaves room for those existing consumers and their growth, the staging area (up to four 512 MiB compressed uploads plus temporary writes), and free-space headroom. Re-measure before setup and before any later cap increase; do not assume a compression ratio. Keep at least 5% free after all reservations.

On the laptop, download `linux-x86_64.tar.gz` and its `.sha256` from an approved release build into `~/Downloads/nativelink-release`, then copy them to the host and unpack as `bduff`. The version below must be the selected release's directory name.

```sh
scp ~/Downloads/nativelink-release/linux-x86_64.tar.gz{,.sha256} ethicsgradient:nativelink-download/
ssh ethicsgradient
cd ~/nativelink-download
sha256sum -c linux-x86_64.tar.gz.sha256
version='<build>-<commit>'
mkdir -p ~/nativelink-cas/releases
python3 -B ~/mono-re/tools/remote-execution/nativelink/release/bundle.py unpack \
  linux-x86_64.tar.gz "$(cut -d' ' -f1 linux-x86_64.tar.gz.sha256)" \
  "$HOME/nativelink-cas/releases/$version"
"$HOME/nativelink-cas/releases/$version/hub/nativelink" --version
# Must report nativelink 1.8.6+compressed-restart.duration-buckets.zstd-at-rest.
```

Check the mount and budget, then create the dedicated namespaces. The content, temp and staging directories must be on the same filesystem so an upload commits by rename. They must be new and empty; never point them at the worker's raw CAS or copy another store into them.

```sh
findmnt /mnt/ssd
df -B1 /mnt/ssd
du -sxB1 /mnt/ssd/*
mkdir -p /mnt/ssd/nativelink-cas/v1.8 ~/nativelink-cas
release="$HOME/nativelink-cas/releases/<build>-<commit>"
install -m 755 "$release/hub/nativelink" "$HOME/nativelink-cas/nativelink"
install -m 644 "$release/cas/ethicsgradient/cas.json5" "$HOME/nativelink-cas/cas.json5"
install -D -m 644 "$release/cas/ethicsgradient/service" \
  "$HOME/.config/systemd/user/nativelink-cas.service"
systemctl --user daemon-reload
systemctl --user enable --now nativelink-cas.service
systemctl --user status nativelink-cas.service
```

The first `deploy-cas` after this manual setup snapshots the installed baseline as the rollback target.

#### Health

Run the probe on the host. It writes a probe blob, reads it back and requires `FindMissingBlobs` to report it present. It does not use the scheduler or need the worker to be registered:

```sh
"$HOME/nativelink-cas/releases/<build>-<commit>/release-probe" cas http://127.0.0.1:50051
curl -fsS http://127.0.0.1:50051/status
journalctl --user --unit nativelink-cas.service --since '-15 min'
```

`cas_preflight` checks the rendered role against `hosts.json`, the data mount and the active unit without draining anything:

```sh
python3 -B "$HOME/nativelink-cas/releases/<build>-<commit>/runtime/install.py" \
  cas_preflight "$HOME/nativelink-cas/releases/<build>-<commit>" ethicsgradient 6ZYE3S7J62
```

#### Changing the role and rollback

A release changes the CAS role only through an explicit command from headcrash as `nativelink-publisher`; the worker rollout never restarts it. `deploy-cas` preflights all selected roles first, then snapshots, restarts and health-checks each one:

```sh
sudo -u nativelink-publisher -H python3 -B \
  /absolute/mono/tools/remote-execution/nativelink/release/controller.py deploy-cas \
  --artifacts /absolute/mono/nativelink-artifacts/<build>-<commit> \
  --host ethicsgradient \
  --identity /tmp/nl-creds/nativelink-key \
  --known-hosts /tmp/nl-creds/nativelink-known-hosts --team 6ZYE3S7J62
```

To restore the recorded previous installation (the pending candidate if a rollout was interrupted, otherwise the last deployed snapshot), run `rollback-cas`. `--release` names the installed CAS release directory whose runtime performs the rollback, normally the current one:

```sh
sudo -u nativelink-publisher -H python3 -B \
  /absolute/mono/tools/remote-execution/nativelink/release/controller.py rollback-cas \
  --host ethicsgradient \
  --release /home/bduff/nativelink-cas/releases/<build>-<commit> \
  --identity /tmp/nl-creds/nativelink-key \
  --known-hosts /tmp/nl-creds/nativelink-known-hosts --team 6ZYE3S7J62
```

A CAS restart interrupts shard reads and writes. Coordinate role changes with the hub, and never delete the CAS namespace as a rollback step. The hub's sharded big-blob configuration depends on this role: bring the role up and verify it before changing the hub, and keep the hub's local big-blob partition available until the shard has proven itself.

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
