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
      notes: "4 TB; being set up as a Linux worker + Buildkite agents (no hub role)",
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

The step's details follow as indented paragraphs and code blocks. `<host>` in a command is the machine's short name.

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

| Host             | Hardware                                                                                   | Role                                                  | Worker slots               | Store cap | Worker data                             | Hub address in worker config | Buildkite agents               |
| ---------------- | ------------------------------------------------------------------------------------------ | ----------------------------------------------------- | -------------------------- | --------- | --------------------------------------- | ---------------------------- | ------------------------------ |
| `headcrash`      | Beelink SER (Ryzen AI 9 HX 470, 24 threads, ~61 GiB usable with a 512 MB UMA frame buffer) | Hub (system unit) + Linux worker + Prometheus/Grafana | 16                         | 150 GB    | `/mnt/ssd/nativelink-linux-worker/v1.8` | `127.0.0.1`                  | `headcrash-1`, `headcrash-2`   |
| `empiricist`     | Beelink SER (AMD), 57 GiB                                                                  | Linux worker + agents                                 | 20                         | 150 GB    | `~/nativelink/worker-v1.8`              | `rbe.local`                  | `empiricist-1`, `empiricist-2` |
| `zoologist`      | Intel NUC11PAHi5, 14 GiB                                                                   | Linux worker + agent                                  | 3                          | 150 GB    | `~/nativelink/worker-v1.8`              | `rbe.local`                  | `zoologist-1`                  |
| `diziet`         | Intel NUC11PAHi5                                                                           | Linux worker + agent                                  | 2                          | 150 GB    | `~/nativelink/worker-v1.8`              | `rbe.local`                  | `diziet-1`                     |
| `ethicsgradient` | Beelink SER (AMD), 4 TB                                                                    | Being onboarded (2026-12-09): Linux worker + agents   | to be set by RAM (J table) | 150 GB    | to be chosen (F7)                       | `rbe.local`                  | to be set (I table)            |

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

  A Mac with an internal disk under about 450 GB needs an external SSD for the CI output bases (section F4; `disk-budget.md`, "Close the shortfalls"). Use a USB/Thunderbolt SSD of at least 200 GB.

- [ ] Name the machine {#a4 who=at-mac hosts=mac}

  System Settings › General › About › Name: `<host>`. The Bonjour name follows after the restart in A6.

- [ ] Turn on Remote Login and Screen Sharing {#a5 who=at-mac hosts=mac}

  System Settings › General › Sharing:
  - **Remote Login** on. Click ⓘ and turn on **Allow full disk access for remote users**. Without it SSH sessions cannot read an external SSD or check privacy grants.
  - **Screen Sharing** on, so the privacy grants in sections I and J can be clicked from your laptop.

- [ ] Restart the Mac {#a6 who=at-mac hosts=mac}

  After A4 and A5. Until then `<host>.local` does not resolve from the laptop.

### Linux

- [ ] Record the firmware version {#a7 who=claude hosts=linux}

  `cat /sys/class/dmi/id/product_name /sys/class/dmi/id/bios_version`, once the OS is up. Boards of one model should ideally run one BIOS, but no update is required for this runbook: zoologist runs `PATGL357.0058` and diziet `PATGL357.0051` (its power setting is reachable on 0051, further down the same page). headcrash runs `GPT.4xx.SERM2.V105`, empiricist `HPT.2xx.SERMP.V035`.

- [ ] Set power-on after AC loss {#a8 who=at-mac hosts=linux}

  The setting cannot be read or changed from the OS and no host has a management controller; after the 2026-08-23 power cut the Linux hosts stayed off for ten days because of it. Choose **Power On** (or **S0 State**), never **Last State**.

  | Board                                                     | Key at power-on | Menu path                                                                                                                                                                                                                                                                                                             |
  | --------------------------------------------------------- | --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
  | Beelink SER (`headcrash`, `empiricist`, `ethicsgradient`) | `Del` or `F7`   | **Restore on AC Power Loss** (older firmware: **State After G3**), under Advanced › ACPI Settings or Chipset › PCH/SoC Power Management, depending on generation → **Power On**. If the option is not shown, try `Ctrl+F1` on the setup screen to reveal advanced options (guess: not yet confirmed on this firmware) |
  | Intel NUC11 (`diziet`, `zoologist`)                       | `F2`            | Power › Secondary Power Settings (scroll down) › **After Power Failure** → **Power On**, `F10` to save                                                                                                                                                                                                                |

  Set on zoologist and diziet on 2026-12-07. Not yet confirmed on headcrash or empiricist: the option was not found on headcrash's newer firmware.

- [ ] Shrink the integrated GPU's reserved memory (AMD Beelink only) {#a9 who=at-mac hosts=linux}

  The Beelink SER ships reserving 32 GB of RAM for the iGPU, which a headless server never uses. Advanced › AMD CBS › NBIO Common Options › GFX Configuration › **UMA Frame Buffer Size** → 512M (anything from 512M to 2G is fine). On headcrash this raised usable memory from about 30 to about 61 GiB (2026-12-08); the memory budgets in J and the repo's `memory.conf` assume it. On empiricist it would recover a few GiB more and has not been done. While in setup, check that Secure Boot does not block the install (guess: may need to be off on a new Beelink; diziet and zoologist boot with it on).

- [ ] Install Ubuntu Server 26.04 LTS {#a10 who=at-mac hosts=linux}

  No desktop, OpenSSH server on, account `bduff`, LVM on the boot disk. Install wired on the built-in port if possible (see C12).

- [ ] Note the second disk {#a11 who=at-mac hosts=linux}

  If the machine has a second NVMe/SATA SSD, it becomes `/mnt/ssd` (F6). Do not use a USB disk for anything the worker or the hub writes.

## B. SSH access and hand-off

- [ ] Add the host to your SSH config {#b1 who=laptop}

  Same key as the other hosts. `HostName %h.local` reaches it over the LAN until Tailscale is up; L4 removes that line.

  ```sh
  cat >> ~/.ssh/config <<'EOF'

  # CI host, by LAN name until it has joined the tailnet
  Host <host>
    HostName %h.local
    User brianduff          # bduff on Linux
    IdentityFile /Users/brianduff/.ssh/home_id_ed25519
    AddKeysToAgent yes
    UseKeychain yes
  EOF
  ```

- [ ] Install your public key {#b2 who=laptop}

  Answer `yes` to the host key question, then type the account password once.

  ```sh
  ssh-copy-id -i ~/.ssh/home_id_ed25519.pub <host>
  ```

- [ ] Confirm passwordless login {#b3 who=laptop}

  Expect the host name, the OS version and the account name, with no prompt.

  ```sh
  ssh -o BatchMode=yes <host> 'hostname; sw_vers -productVersion 2>/dev/null || lsb_release -ds; id -un'
  ```

- [ ] Allow sudo without a password, for the duration of setup {#b4 who=laptop}

  This is what lets the `who=claude` steps be done over SSH; L3 removes it. Without it every `sudo` command below is yours, over `ssh -t`. Use `bduff` instead of `brianduff` on Linux.

  ```sh
  ssh -t <host> 'echo "brianduff ALL=(ALL) NOPASSWD: ALL" | sudo tee /etc/sudoers.d/ci-bootstrap >/dev/null && sudo chmod 440 /etc/sudoers.d/ci-bootstrap && sudo visudo -cf /etc/sudoers.d/ci-bootstrap'
  ssh <host> 'sudo -n true && echo SUDO_OK'
  ```

  Expect `parsed OK`, then `SUDO_OK`. **Hand-off point:** from here every `who=claude` step can be done for you.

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

  `ssh -t <host> 'sudo fdesetup disable'`, then wait for `fdesetup status` to print `FileVault is Off.`

- [ ] Enable automatic login {#c4 who=screen-sharing hosts=mac}

  Every service on a Mac is a LaunchAgent in the GUI session (Buildkite agents, the worker, Beszel, exporters); nothing starts after a reboot until `brianduff` is logged in at the console. Run it in **Terminal on the Mac itself**: over SSH it fails with `SACSetAutoLoginPassword error:22`. The trailing `-password -` is what makes it ask.

  ```sh
  sudo sysadminctl -autologin set -userName brianduff -password -
  ```

  Confirm from the laptop: `ssh <host> 'sysadminctl -autologin status; sudo ls -l /etc/kcpassword'` (expect `Automatic login user: brianduff` and a root-owned `/etc/kcpassword`).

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

- [ ] Turn Spotlight indexing off {#c8 who=claude hosts=mac}

  `sudo mdutil -a -i off; mdutil -a -s`. Later steps also drop `.metadata_never_index` markers in build directories. (Spotlight on an external volume is turned off per volume in F.)

- [ ] Quiet the rest {#c9 who=claude hosts=mac}

  ```sh
  sudo defaults write /Library/Preferences/com.apple.TimeMachine DoNotOfferNewDisksForBackup -bool true
  sudo defaults write "/Library/Application Support/CrashReporter/DiagnosticMessagesHistory.plist" AutoSubmit -bool false
  sudo systemsetup -settimezone America/Chicago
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

- [ ] Record what the machine is {#c11 who=claude hosts=linux}

  The board model gives the BIOS menu path for A8.

  ```sh
  . /etc/os-release; echo "$PRETTY_NAME"; uname -r; nproc; free -g | sed -n 2p
  cat /sys/class/dmi/id/sys_vendor /sys/class/dmi/id/product_name /sys/class/dmi/id/board_name /sys/class/dmi/id/bios_version
  lsblk -o NAME,SIZE,TYPE,TRAN,FSTYPE,LABEL,MOUNTPOINT,MODEL
  ip -br addr | grep -v '^lo'
  ```

  On an AMD Beelink, `free -g` reporting about 32 GB less than installed means A9 has not been done.

- [ ] Give the built-in network port an IPv4 address {#c12 who=claude hosts=linux}

  The Ubuntu installer configures DHCP only on the port used during installation; on headcrash that was a USB adapter, and after it was unplugged the built-in `eno1` had no IPv4 address. Make `/etc/netplan/00-installer-config.yaml` name the built-in port (match by MAC address) with `dhcp4: true`, then `sudo netplan generate && sudo netplan apply`. Expect a `192.168.4.x/22` address on the built-in port.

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

- [ ] Never sleep, suspend or hibernate {#c15 who=claude hosts=linux}

  ```sh
  sudo systemctl mask sleep.target suspend.target hibernate.target hybrid-sleep.target
  sudo mkdir -p /etc/systemd/logind.conf.d
  printf '[Login]\nHandleLidSwitch=ignore\nHandleLidSwitchExternalPower=ignore\nHandleSuspendKey=ignore\nHandleHibernateKey=ignore\nIdleAction=ignore\n' | sudo tee /etc/systemd/logind.conf.d/50-never-sleep.conf >/dev/null
  sudo systemctl kill -s HUP systemd-logind
  ```

- [ ] Security updates without surprise restarts {#c16 who=claude hosts=linux}

  Unattended security updates stay on; the machine never reboots itself, and `needrestart` leaves the agent and the login user's services (the worker) alone.

  ```sh
  printf 'Unattended-Upgrade::Automatic-Reboot "false";\n' | sudo tee /etc/apt/apt.conf.d/52-ci-no-auto-reboot >/dev/null
  if [ -d /etc/needrestart ]; then sudo mkdir -p /etc/needrestart/conf.d
    printf '$nrconf{override_rc}{qr(^buildkite-agent)} = 0;\n$nrconf{override_rc}{qr(^user@)} = 0;\n' | sudo tee /etc/needrestart/conf.d/50-ci.conf >/dev/null; fi
  ```

- [ ] Answer as `<host>.local` on IPv4 only {#c17 who=claude hosts=linux}

  Set `use-ipv6=no` and `publish-aaaa-on-ipv4=no` in `/etc/avahi/avahi-daemon.conf`, then `sudo systemctl restart avahi-daemon`.

- [ ] Firewall {#c18 who=claude hosts=linux}

  Workers need no inbound ports beyond SSH, the tailnet and the sandbox status reporter (TCP 9787, from the LAN).

  ```sh
  sudo ufw allow OpenSSH
  sudo ufw allow in on tailscale0
  sudo ufw allow 5353/udp
  sudo ufw allow from 192.168.4.0/22 to any port 9787 proto tcp
  sudo ufw --force enable
  ```

- [ ] Swap {#c19 who=claude hosts=linux}

  A worker host needs swap for action peaks (headcrash: `/swap.img` 8G plus `/swap2.img` 24G; the other workers have the installer's single file). Use the idempotent `add_swap` snippet in `tools/remote-execution/README.md`, "The hub unit and the host's memory".

## D. Packages and tools

### macOS

- [ ] Install Homebrew {#d1 who=claude hosts=mac}

  (also installs the Command Line Tools).

  ```sh
  NONINTERACTIVE=1 /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
  echo 'eval "$(/opt/homebrew/bin/brew shellenv zsh)"' >> ~/.zprofile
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

  SwiftBar with a one-line plugin, started by the LaunchAgent `local.swiftbar`, so a Screen Sharing window says which machine it is. Install with `brew install --cask swiftbar`, clear quarantine (`xattr -dr com.apple.quarantine /Applications/SwiftBar.app`), write `~/Library/Application Support/SwiftBar/Plugins/hostname.1h.sh` printing `scutil --get LocalHostName`, set `com.ameba.SwiftBar PluginDirectory` and `SUEnableAutomaticChecks false`, and bootstrap `~/Library/LaunchAgents/local.swiftbar.plist` (`/usr/bin/open -a /Applications/SwiftBar.app`, `RunAtLoad`, `LimitLoadToSessionType Aqua`). Copy the plist from any fleet Mac.

- [ ] Check out the remote-execution files {#d5 who=claude hosts=mac}

  Later steps install exporters and probes from this sparse checkout. Keep it on the internal disk.

  ```sh
  [ -d ~/mono-re ] || { git clone --depth 1 --filter=blob:none --sparse https://github.com/spinyfin/mono.git ~/mono-re && git -C ~/mono-re sparse-checkout set tools/remote-execution; }
  git -C ~/mono-re pull -q; git -C ~/mono-re log -1 --format='%h %s'
  ```

### Linux

- [ ] Allow unprivileged user namespaces {#d6 who=claude hosts=linux}

  Ubuntu blocks them through AppArmor; without them Bazel's `linux-sandbox` is silently never registered on the agent, and the worker's bubblewrap sandbox cannot start. Check as the agent user and as `bduff`.

  ```sh
  echo 'kernel.apparmor_restrict_unprivileged_userns = 0' | sudo tee /etc/sysctl.d/60-bazel-linux-sandbox.conf
  sudo sysctl --system >/dev/null
  unshare -Urm true && echo SANDBOX_OK
  ```

- [ ] Install bazelisk as `bazel`, and the tools release jobs call {#d7 who=claude hosts=linux}

  Bazelisk 1.29.0 `.deb` from its GitHub release (`ln -s bazelisk /usr/bin/bazel` if missing), `gh` from cli.github.com's apt repository, Node 26 (NodeSource), and the Azure CLI (flunge's deploy step).

- [ ] Match the host tools the workers have {#d8 who=claude hosts=linux}

  A Linux CI step's tests run on the workers with the host tools as the agent resolved them (`_RUNTIME_TOOLS` in `tools/test-sandbox/repositories.bzl`), so every agent and worker must resolve them to the same paths. On 2026-11-19 `awk` was the one that differed (headcrash's agent resolved `gawk`, the workers had only `mawk`). Compare `readlink -f /usr/bin/awk` (and the rest of `_RUNTIME_TOOLS`) across all Linux hosts and make them agree. Since then the workers have `gawk` (diziet got it on 2026-12-08), and empiricist and zoologist resolve `awk` to `/usr/bin/gawk` while headcrash's agent was pinned to `mawk`. Install both on every Linux host so either resolved path exists everywhere: `sudo apt-get install -y gawk mawk`. If a tool path changes on an agent after a build, delete `/mnt/ssd/bazel/output_base` (the host-tool snapshot is cached there).

## E. Tailscale

### macOS

The fleet runs the Homebrew daemon, not the Mac app, so the tunnel is up before anyone logs in.

- [ ] Start `tailscaled` as a root daemon {#e1 who=claude hosts=mac}

  ```sh
  sudo /opt/homebrew/bin/brew services start tailscale
  for i in $(seq 1 20); do [ -S /var/run/tailscaled.socket ] && break; sleep 1; done
  ```

- [ ] Join the tailnet {#e2 who=browser hosts=mac}

  The command prints a login URL; open it on the laptop and approve the machine.

  ```sh
  sudo /opt/homebrew/bin/tailscale up --hostname=<host> --accept-routes --operator=brianduff
  tailscale ip -4
  ```

### Linux

- [ ] Install `tailscaled` {#e5 who=claude hosts=linux}

  `curl -fsSL https://tailscale.com/install.sh | sh`.

- [ ] Join the tailnet {#e6 who=browser hosts=linux}

  `sudo tailscale up --hostname=<host> --operator=bduff`, then approve the URL.

### Both

- [ ] Disable key expiry for `<host>` {#e3 who=browser}

  A node key expires after 180 days and the machine drops off the tailnet. In [login.tailscale.com/admin/machines](https://login.tailscale.com/admin/machines), search `<host>`, **⋯** › **Disable key expiry**. Confirm:

  ```sh
  ssh <host> 'tailscale status --json' | python3 -c "import json,sys; print('key expiry:', json.load(sys.stdin)['Self'].get('KeyExpiry') or 'disabled')"
  ```

- [ ] Check that the hub answers over Tailscale and on the LAN {#e4 who=claude}

  CI on this host reaches the hub as `rbe.dubh.org` (DNS A record for headcrash's Tailscale address, 100.125.86.125); the worker reaches it as `rbe.local`, published by headcrash's `rbe-alias.service`. If `rbe.local` does not resolve, the host is not on the hub's LAN.

  ```sh
  # macOS
  dscacheutil -q host -a name rbe.dubh.org | grep ip_address
  curl -s --max-time 10 -o /dev/null -w 'tailnet %{http_code}\n' http://rbe.dubh.org:50051/status
  dscacheutil -q host -a name rbe.local | grep ip_address
  nc -z -G 5 rbe.local 50061 && echo WORKER_PORT_OK
  # Linux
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

- [ ] Create the internal volume named `ssd` {#f1 who=claude hosts=mac}

  CI sizes its disk cache to a share of whatever volume it finds, and `df` reports the quota as the volume size.

  ```sh
  DISK=$(diskutil info -plist / | plutil -extract ParentWholeDisk raw -)
  GB=$(( $(diskutil info -plist / | plutil -extract APFSContainerSize raw -) / 1000000000 ))
  Q=40; [ "$GB" -ge 450 ] && Q=100
  sudo diskutil apfs addVolume $DISK APFS ssd -quota "$Q"g
  sudo chown brianduff:staff /Volumes/ssd
  sudo mdutil -i off /Volumes/ssd
  ```

  Expect a 37Gi volume (`Capacity Quota: 40000000000 B`) on a 228 GB mini, 93Gi on a larger disk.

- [ ] Create the cache directories and index markers {#f2 who=claude hosts=mac}

  ```sh
  mkdir -p /Volumes/ssd/bazel/disk_cache /Volumes/ssd/bazel/repo_cache
  mkdir -p ~/Library/Caches/bazel /private/var/tmp/bazel_darwin_ci_output_base
  touch /Volumes/ssd/.metadata_never_index ~/Library/Caches/bazel/.metadata_never_index /private/var/tmp/bazel_darwin_ci_output_base/.metadata_never_index
  ```

- [ ] An external SSD must mount with no user logged in, and must not be in `/etc/fstab` {#f3 who=laptop hosts=mac}

  (needs your password). An external volume that mounts at login belongs to the login session; on skaffen a `configd` restart briefly left no logged-in user and macOS unmounted `/Volumes/ssd`, and every job then failed with `/Volumes/ssd (Permission denied)`. A volume listed in `/etc/fstab` does not get its mount point recreated after a restart (skaffen and zakalwe came back without the SSD on 2026-11-22).

  ```sh
  sudo defaults write /Library/Preferences/SystemConfiguration/autodiskmount AutomountDisksWithoutUserLogin -bool true
  sudo sed -i '' '\|/Volumes/ssd|d' /etc/fstab
  ```

  Applies to every external disk: `/Volumes/ssd` and `/Volumes/build-storage`. After any restart check `mount | grep /Volumes/` before trusting the host.

- [ ] Format the external build disk and move the CI output bases onto it {#f4 who=laptop hosts=mac}

  Needed on any Mac whose internal disk cannot carry the output bases within the headroom target (the three M6 minis did this in December 2026; zakalwe uses `/Volumes/ssd/bazel/ci-output-bases`). The disk must be **case-insensitive APFS**: a case-sensitive output base breaks `mac-app-build` xctest bundle loading.

  ```sh
  diskutil list external physical          # find the disk identifier
  diskutil eraseDisk APFS build-storage GPT /dev/diskN   # APFS, not APFSX (case-sensitive)
  diskutil info /Volumes/build-storage | grep Personality   # must read plain APFS
  sudo mdutil -i off /Volumes/build-storage
  ```

  On a new host with no output bases yet, create the target and the symlink directly:

  ```sh
  sudo mkdir -p /Volumes/build-storage/ci-output-bases && sudo chown brianduff:staff /Volumes/build-storage/ci-output-bases
  rmdir /private/var/tmp/bazel_darwin_ci_output_base 2>/dev/null || true
  ln -s /Volumes/build-storage/ci-output-bases /private/var/tmp/bazel_darwin_ci_output_base
  chown -h brianduff:staff /private/var/tmp/bazel_darwin_ci_output_base
  stat -f '%u %Su' /private/var/tmp/bazel_darwin_ci_output_base   # must be 501 brianduff
  touch /Volumes/build-storage/.metadata_never_index
  ```

  The symlink itself must be owned by `brianduff`. One made with `sudo ln -s` is owned by root, and every Bazel job then fails with `error: 13 Permission denied` (2026-12-08); repair with `sudo chown -h brianduff:staff /private/var/tmp/bazel_darwin_ci_output_base`.

  On a host that already has output bases, follow the copy-and-verify migration in `disk-budget.md`, "Close the shortfalls", with every Bazel server stopped. Compare with `rsync -rlptDnciO --delete` (itemized, no owner/group), as that document does; a plain `diff -qr` follows dangling Bazel convenience symlinks and exits 2 (`diff -qr --no-dereference` was used by hand on the first hosts). Output bases contain read-only files: `chmod -R u+w` the old copy before deleting it. Before resuming agents, run the local `//tools/boss/app-macos/...` test gate from that document. A disconnected disk must stop builds; do not recreate the mount point on the internal disk.

- [ ] Watch for privacy prompts on the external disk {#f5 who=screen-sharing hosts=mac}

  A removable-volume privacy prompt that nobody answers blocks filesystem calls in the kernel while SSH still answers. On the three Macs with `/Volumes/build-storage`, prompts naming `nativelink` appeared after the output bases moved (2026-12-09), and are suspected in git-fetch stalls there; zakalwe's `/Volumes/ssd` has not prompted. Keep Screen Sharing open through the first jobs and answer **Allow** for the process named. How to pre-grant this durably is still open (see J5 and I7).

### Linux

- [ ] `/mnt/ssd` for the agent's Bazel directories {#f6 who=claude hosts=linux}

  `.ci.linux.startup.bazelrc` and `.ci.bazelrc` hard-code `/mnt/ssd/bazel`. On a second internal SSD: one GPT partition, ext4 with no root reservation. Without a second disk (headcrash), a logical volume on the boot disk. Always `nofail`, so a missing disk cannot drop an unattended boot into an emergency shell.

  ```sh
  # Second disk (DISK=/dev/disk/by-id/..., checked empty with wipefs -n and smartctl -H first)
  sudo parted -s $DISK mklabel gpt mkpart ssd ext4 1MiB 100%
  sudo udevadm settle; sudo mkfs.ext4 -L ssd -m 0 $DISK-part1
  # or, on the boot disk's volume group: sudo lvcreate -y -L 600G -n ssd ubuntu-vg; sudo mkfs.ext4 -q -L ssd /dev/ubuntu-vg/ssd
  sudo mkdir -p /mnt/ssd
  echo "UUID=$(sudo blkid -s UUID -o value <partition-or-lv>) /mnt/ssd ext4 defaults,nofail 0 2" | sudo tee -a /etc/fstab
  sudo systemctl daemon-reload && sudo mount /mnt/ssd
  sudo mkdir -p /mnt/ssd/bazel && sudo chown buildkite-agent:buildkite-agent /mnt/ssd/bazel   # after I8 creates the user
  ```

- [ ] A directory for the worker's store {#f7 who=claude hosts=linux}

  The worker runs as `bduff`, so its store must be somewhere `bduff` can write. On the older workers it is `~/nativelink/worker-v1.8` on the boot disk; on headcrash it is `/mnt/ssd/nativelink-linux-worker/v1.8`. A store with a 150 GB cap takes about twice that on disk (executable copies are not counted). Pick the disk with room and record the path; it goes into `hosts.json` (J).

  ```sh
  sudo install -d -o bduff -g bduff /mnt/ssd/nativelink-linux-worker
  ```

- [ ] Move the Buildkite agent's cache off `/` {#f8 who=claude hosts=linux}

  When the root filesystem is small: on headcrash `/var/lib/buildkite-agent/.cache` reached 28 GB within hours on a 98 GB root and is now a symlink to `/mnt/ssd/buildkite-agent-home/cache`.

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

  Expect `Xcode 27.2 / Build version 27B52`, `Xcode 26.5 / Build version 17F42`, and `xcodebuild -checkFirstLaunchStatus` returning 0.

- [ ] Install the iOS 26.5 simulator runtime {#g3 who=claude hosts=mac}

  `env DEVELOPER_DIR=/Applications/Xcode-26.5.0.app/Contents/Developer xcodebuild -downloadPlatform iOS` (23F77, about 8 GB). Skip on a 228 GB Mac unless a pipeline needs it: on zakalwe a simulator runtime was one of the consumers that filled the disk.

## H. GitHub access

Buildkite checks out over SSH as you, and release steps push tags with the same key. Each host has its own account key; the repos have no deploy keys.

### macOS

- [ ] Generate the host key {#h1 who=claude hosts=mac}

  ```sh
  ssh-keygen -t ed25519 -N '' -C "brianduff@<host>" -f ~/.ssh/id_ed25519
  ssh-keyscan -t ed25519 github.com >> ~/.ssh/known_hosts
  ```

- [ ] Add the key to your GitHub account {#h2 who=laptop hosts=mac}

  ```sh
  gh auth refresh -h github.com -s admin:public_key   # only if the next line is refused for scope
  ssh <host> 'cat ~/.ssh/id_ed25519.pub' | gh ssh-key add - --title "<host>"
  ```

- [ ] Verify checkout access {#h3 who=claude hosts=mac}

  `ssh -T git@github.com; git ls-remote git@github.com:spinyfin/mono.git HEAD`.

- [ ] Sign `gh` in on the host {#h4 who=screen-sharing hosts=mac}

  In Terminal on the Mac (the token goes into the login keychain, which only the GUI session can read; over SSH `gh auth status` misreports it as invalid):

  ```sh
  gh auth login -h github.com -p ssh --skip-ssh-key -w
  ```

### Linux

- [ ] Generate the agent's key {#h5 who=claude hosts=linux}

  As `buildkite-agent` (after I8):

  ```sh
  sudo -u buildkite-agent -H bash -c 'mkdir -p -m 700 ~/.ssh && ssh-keygen -q -t ed25519 -N "" -C "buildkite-agent@<host>" -f ~/.ssh/id_ed25519 && ssh-keyscan -t ed25519 github.com >> ~/.ssh/known_hosts 2>/dev/null; cat ~/.ssh/id_ed25519.pub'
  ```

- [ ] Add it to your GitHub account {#h6 who=laptop hosts=linux}

  `ssh <host> 'sudo cat /var/lib/buildkite-agent/.ssh/id_ed25519.pub' | gh ssh-key add - --title "<host> buildkite-agent"`.

- [ ] Verify {#h7 who=claude hosts=linux}

  `sudo -u buildkite-agent -H git ls-remote git@github.com:spinyfin/mono.git HEAD`.

- [ ] Sign `gh` in as the agent user {#h8 who=laptop hosts=linux}

  (works over SSH on Linux: the token is a file): `ssh -t <host> 'sudo -u buildkite-agent -H gh auth login -h github.com -p ssh --skip-ssh-key -w'`.

## I. Buildkite agents

Agent tokens: one per host in the `flunge` org's Default cluster, described `<host> (Mac OS)` or `<host> (Linux)`. Get one from Buildkite (Agents › Default cluster › Agent Tokens) or create it with `bk api -X POST /clusters/<cluster-id>/tokens`; write it straight to the host without displaying it (`… | ssh <host> 'umask 077; cat > ~/.buildkite-agent-token'`). Never paste a token into a document or a ticket.

| Host type    | `macos-arm64` agents       | `bazel-any` agents                        | Notes                                                          |
| ------------ | -------------------------- | ----------------------------------------- | -------------------------------------------------------------- |
| Mac mini     | 2 (`<host>-1`, `<host>-2`) | 2 (`<host>-1-any`, `<host>-2-any`)        |                                                                |
| Mac Studio   | 4 (`spawn=4`)              | 2                                         | Raised on 2026-12-03: `macos-arm64` jobs waited 20 min at p95. |
| Linux worker | n/a                        | 1–2 (`<host>-1`, `<host>-2`), size by RAM | `os=linux,arch=amd64`                                          |

Start every new host's `bazel-any` agents on `queue=bazel-any-test`, smoke-test, then go live.

### macOS

- [ ] Create an agent token for `<host>` {#i1 who=laptop hosts=mac}

  Written to `~/.buildkite-agent-token` on the host as above.

- [ ] Write the two agent configs {#i2 who=claude hosts=mac}

  Agent names are fixed instead of `%hostname`.

  ```sh
  D=/opt/homebrew/etc/buildkite-agent
  T=$(cat ~/.buildkite-agent-token)
  mkdir -p $D/hooks /opt/homebrew/var/buildkite-agent/builds /opt/homebrew/var/buildkite-agent/plugins /opt/homebrew/var/log
  touch /opt/homebrew/var/buildkite-agent/builds/.metadata_never_index
  cat > $D/buildkite-agent.cfg <<EOF
  token="$T"
  name="<host>-%spawn"
  spawn=2
  tags="queue=macos-arm64,os=darwin,arch=arm64"
  build-path="/opt/homebrew/var/buildkite-agent/builds"
  hooks-path="/opt/homebrew/etc/buildkite-agent/hooks"
  plugins-path="/opt/homebrew/var/buildkite-agent/plugins"
  EOF
  sed -e 's/%spawn"/%spawn-any"/' -e 's/queue=macos-arm64/queue=bazel-any-test/' $D/buildkite-agent.cfg > $D/buildkite-agent-bazel-any.cfg
  chmod 600 $D/*.cfg; rm ~/.buildkite-agent-token
  ```

  On a Mac Studio set `spawn=4` in `buildkite-agent.cfg`.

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

- [ ] Write the two LaunchAgents {#i4 who=claude hosts=mac}

  `~/Library/LaunchAgents/homebrew.mxcl.buildkite-agent@3.plist` and `…@3-bazel-any.plist`, each running `/opt/homebrew/bin/buildkite-agent start --config /opt/homebrew/etc/buildkite-agent/buildkite-agent[-bazel-any].cfg`, with `PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`, `ProcessType Interactive`, `RunAtLoad`, `KeepAlive {SuccessfulExit false}`, logs in `/opt/homebrew/var/log/buildkite-agent[-bazel-any].log`. Copy from a fleet Mac and `plutil -lint`. Do not run `brew services start buildkite-agent@3`; it rewrites the first plist. Both load at the next login whatever step you are on: if the Mac restarts before I6, `launchctl bootout` the jobs that should not run yet.

- [ ] Smoke-test on `bazel-any-test` {#i5 who=claude hosts=mac}

  Create the build through the API (`bk build create` waits for a terminal and hangs in an agent session).

  ```sh
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/homebrew.mxcl.buildkite-agent@3-bazel-any.plist
  # Laptop
  bk api -X POST /pipelines/mono/builds -d '{"commit":"HEAD","branch":"main","message":"smoke: <host>","env":{"BUILDKITE_ANY_QUEUE":"bazel-any-test"}}' | jq -r '[.number,.state,.web_url] | @tsv'
  ```

  Expect `bazel-build-test` and `checks` green on `<host>-N-any` with no "building locally" annotation. Keep Screen Sharing open on the first job: answer any privacy prompt naming `buildkite-agent` (I7).

- [ ] Go live on both queues {#i6 who=claude hosts=mac}

  While the test agents are idle:

  ```sh
  sed -i '' 's/queue=bazel-any-test/queue=bazel-any/' /opt/homebrew/etc/buildkite-agent/buildkite-agent-bazel-any.cfg
  launchctl kickstart -k gui/$(id -u)/homebrew.mxcl.buildkite-agent@3-bazel-any
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/homebrew.mxcl.buildkite-agent@3.plist
  ```

  The first `mac-app-build` on `<host>-1`/`-2` is the only check the `macos-arm64` agents get; watch it.

- [ ] Full Disk Access for `buildkite-agent`, only if a prompt names it {#i7 who=screen-sharing hosts=mac}

  Not part of the baseline. On 2026-12-08 Full Disk Access was granted to `buildkite-agent` while chasing job failures on the external-disk Macs; the real cause turned out to be the root-owned output-base symlink (F4), so the grant is probably unnecessary. If a privacy prompt does name `buildkite-agent`: System Settings › Privacy & Security › **Full Disk Access** › **+**, ⌘⇧G, the path the prompt names. The grant is tied to the versioned Homebrew Cellar path (`/opt/homebrew/Cellar/buildkite-agent@3/<version>/bin/buildkite-agent`), so it stops applying after `brew upgrade buildkite-agent@3` (N3). Full Disk Access has not reliably prevented removable-volume prompts on its own (README, "Mac worker volume stalls"); the volume probe (K5) is the safety net.

### Linux

- [ ] Install buildkite-agent 3.127.1 and hold it {#i8 who=claude hosts=linux}

  ```sh
  curl -fsSL https://keys.openpgp.org/vks/v1/by-fingerprint/32A37959C2FA5C3C99EFBC32A79206696452D198 | sudo gpg --dearmor -o /usr/share/keyrings/buildkite-agent-archive-keyring.gpg
  echo "deb [signed-by=/usr/share/keyrings/buildkite-agent-archive-keyring.gpg] https://apt.buildkite.com/buildkite-agent stable main" | sudo tee /etc/apt/sources.list.d/buildkite-agent.list
  sudo apt-get update && sudo apt-get install -y buildkite-agent=3.127.1-12577 && sudo apt-mark hold buildkite-agent
  ```

- [ ] Create an agent token {#i9 who=laptop hosts=linux}

  As above, description `<host> (Linux)`.

- [ ] Write the agent config and environment hook {#i10 who=claude hosts=linux}

  `spawn` by RAM (a rustc can peak at 2–3 GB).

  ```sh
  T=$(cat ~/.buildkite-agent-token)
  sudo tee /etc/buildkite-agent/buildkite-agent.cfg >/dev/null <<EOF
  token="$T"
  name="<host>-%spawn"
  spawn=2
  tags="queue=bazel-any-test,os=linux,arch=amd64"
  tags-from-host=false
  build-path="/var/lib/buildkite-agent/builds"
  hooks-path="/etc/buildkite-agent/hooks"
  plugins-path="/etc/buildkite-agent/plugins"
  EOF
  sudo tee /etc/buildkite-agent/hooks/environment >/dev/null <<'EOF'
  #!/bin/bash
  export CI_BAZEL_REMOTE_EXECUTOR="grpc://rbe.local:50051"
  # Copy CI_LINUX_SANDBOX_STATUS_URLS from an existing Linux agent's hook (J15).
  EOF
  sudo chown buildkite-agent:buildkite-agent /etc/buildkite-agent/buildkite-agent.cfg /etc/buildkite-agent/hooks/environment
  sudo chmod 600 /etc/buildkite-agent/buildkite-agent.cfg; sudo chmod 755 /etc/buildkite-agent/hooks/environment
  rm ~/.buildkite-agent-token
  ```

  Use `arch=amd64` (empiricist's agents historically registered the typo `arg=amd64`).

- [ ] Limit the agent's resources on a host that also runs a worker {#i11 who=claude hosts=linux}

  A system drop-in keeps CI jobs from starving the worker (and, on headcrash, the hub). headcrash's is in the repo (`nativelink/headcrash-worker/host/buildkite-agent.service.d/50-coordinator.conf`: `MemoryHigh=16G`, `MemoryMax=20G`, `Nice=10`, `CPUWeight=20`, `IOWeight=20`). Use absolute limits sized so agent + worker + OS fit in RAM; percentages overcommit when summed.

  ```sh
  sudo mkdir -p /etc/systemd/system/buildkite-agent.service.d
  sudo install -m 644 <checkout>/tools/remote-execution/nativelink/headcrash-worker/host/buildkite-agent.service.d/50-coordinator.conf /etc/systemd/system/buildkite-agent.service.d/   # then edit the limits for this host
  sudo systemctl daemon-reload
  ```

- [ ] Start at boot and smoke-test {#i12 who=claude hosts=linux}

  `buildkite-agent.service` is a system unit: it starts at boot with nobody logged in, and must stay that way (no lingering for `buildkite-agent`).

  ```sh
  sudo systemctl enable --now buildkite-agent
  systemctl is-enabled buildkite-agent; systemctl is-active buildkite-agent
  ```

  Then the same API smoke build as I5 on `bazel-any-test`.

- [ ] Go live {#i13 who=claude hosts=linux}

  `sudo sed -i 's/queue=bazel-any-test/queue=bazel-any/' /etc/buildkite-agent/buildkite-agent.cfg && sudo systemctl restart buildkite-agent` while idle.

## J. NativeLink remote-execution worker

Workers are deployed and upgraded by the gated release pipeline (`tools/remote-execution/nativelink/release/README.md`): main builds the patched 1.8.6 worker for `darwin-arm64` and `linux-x86_64`, signs the Mac binary with the Developer ID identity, and a Buildkite block ("Roll out NativeLink <version>?") deploys it to every host in `release/hosts.json` from the `nativelink-publisher` account on headcrash. The rollout requires every inventoried host to be reachable, to match its declared settings, and to be registered with the scheduler before it drains anything. So a new host is first installed by hand from a release artifact (J1–J7 on a Mac, J10–J16 on Linux), then added to `hosts.json` (J8, J17) so later releases cover it. Never restart the hub for this: a restart fails every build in flight. The first signed fleet rollout completed on all twelve hosts on 2026-12-08.

Slots: start at the value for the host's class and raise only after a day of real traffic on the Workers dashboard (throughput still rising at full load, nothing failing). A changed plist takes effect only after `launchctl bootout` + `bootstrap`; a kickstart keeps the old values. After the host is in `hosts.json`, change slots only through `hosts.json` and the gated rollout.

| Host class                | Starting slots                                          | Store cap                           | Notes                                              |
| ------------------------- | ------------------------------------------------------- | ----------------------------------- | -------------------------------------------------- |
| 10-core M4 mini, 16 GB    | 12                                                      | 40 GB (25 GB on a full 228 GB disk) |                                                    |
| 12-core M6 mini, 16 GB    | 10                                                      | 40 GB                               | determinist was cut from 18 on 2026-12-02          |
| 18-core Mac Studio, 64 GB | 22, then 28                                             | 40 GB                               | cores are the limit, not memory                    |
| Linux                     | by RAM: about one slot per 2–3 GB left after the agents | 150 GB                              | headcrash 16, empiricist 20, zoologist 3, diziet 2 |

### macOS

- [ ] Fetch the signed worker from the latest release {#j1 who=claude hosts=mac}

  Release artifacts are `nativelink-artifacts/<build>-<commit>/darwin-arm64.tar.gz` (+ `.sha256`) on the mono build that ran the "Roll out NativeLink" block (find it in Buildkite, or start one with `bk build create -p mono -b main -e NATIVELINK_RELEASE=1`). Do not copy a binary from another Mac by hand: the installer verifies the Developer ID signature and team. Stage on the internal disk and check the digest:

  ```sh
  mkdir -p ~/nativelink-stage && cd ~/nativelink-stage
  # download darwin-arm64.tar.gz and its .sha256 from the release build (bk artifacts download ...), then
  shasum -a 256 -c darwin-arm64.tar.gz.sha256 && tar -xzf darwin-arm64.tar.gz
  ```

  (Guess: the exact `bk artifacts download` invocation and bundle layout were not exercised for a fresh host; the fleet received the signed binary through the rollout itself.)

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

  `worker-macos.json5` and `action-env.sh` are the same on every Mac; the plist carries what differs. The hub is `rbe.local` (worker traffic stays on the LAN, off Tailscale).

  ```sh
  RE=~/mono-re/tools/remote-execution/nativelink
  cd ~/nativelink
  install -m 644 $RE/worker-macos.json5 . && install -m 755 $RE/action-env.sh .
  touch xcode-strict .metadata_never_index
  P=~/Library/LaunchAgents/com.brianduff.nativelink.plist
  sed -e "s#USER_HOME#$HOME#g" -e "s#WORKER_NAME#<host>#g" -e "s#HUB_HOST#rbe.local#g" $RE/com.brianduff.nativelink.plist > $P
  /usr/libexec/PlistBuddy -c "Set :EnvironmentVariables:NL_WORKER_SLOTS <slots>" -c "Set :EnvironmentVariables:NL_WORKER_STORE_MAX_BYTES 40000000000" $P
  plutil -lint $P && plutil -p $P | grep NL_
  ```

  Expect `NL_WORKER_NAME <host>`, `rbe.local:50051`/`:50061`, `NL_WORKER_DATA /Users/brianduff/nativelink/v1.8`, the slots and `40000000000`. Keep the store on the internal disk unless the disk is too small; a store on an external disk needs the extra grant in J5.

- [ ] Check the Xcode wrapper before any action runs {#j4 who=claude hosts=mac}

  With `xcode-strict` an action fails outright when its Xcode is missing.

  ```sh
  env -i XCODE_VERSION_OVERRIDE=27.2.0.27B52 APPLE_SDK_PLATFORM=MacOSX APPLE_SDK_VERSION_OVERRIDE=27.2 ~/nativelink/action-env.sh /usr/bin/env | grep -E 'DEVELOPER_DIR|SDKROOT'
  env -i XCODE_VERSION_OVERRIDE=26.5.0.17F42 ~/nativelink/action-env.sh /usr/bin/env | grep DEVELOPER_DIR
  ```

- [ ] Privacy grants for the worker {#j5 who=screen-sharing hosts=mac}

  Three separate grants. Developer ID signing keeps the identity stable across releases, so these should survive upgrades; every rollout re-checks Local Network on every Mac.
  1. **Developer Tools**: `sudo spctl developer-mode enable-terminal` (over SSH) so the list exists, then System Settings › Privacy & Security › Developer Tools › **+**, ⌘⇧G, `/Users/brianduff/nativelink/nativelink`, switch on. Without it macOS malware-scans every compiler the worker stages (`syspolicyd`/`XprotectService` at the top of `ps`). Remove any old ad-hoc `nativelink` entry.
  2. **Local Network**: run the one-time grant helper from your laptop while watching the Mac's screen, and click **Allow** when told. It runs the signed binary from the staged release under a temporary LaunchAgent and only succeeds when that binary opens a TCP connection to the hub. A plain `nc`/SSH test proves nothing for the worker's identity.

     ```sh
     python3 -B <mono checkout>/tools/remote-execution/nativelink/release/controller.py grant-local-network \
       --host <host> --release /Users/brianduff/nativelink/releases/<build>-<commit> \
       --identity <deploy key> --known-hosts <pinned known_hosts> --team 6ZYE3S7J62
     ```

     The same check can run on the host itself from the staged release: `ssh -t <host> 'python3 -B ~/nativelink/releases/<build>-<commit>/runtime/install.py grant_local_network ~/nativelink/releases/<build>-<commit> <host> 6ZYE3S7J62'`. Grants used to land on the wrong binary because the signed and ad-hoc builds shared one Mach-O UUID; mono#4418 gave the signed build a unique UUID, so a grant to an old ad-hoc `nativelink` entry does not count. If the release has not been staged on this host yet (a fresh host), approve the worker's first start (J6) and click **Allow** on the prompt, or turn `com.brianduff.nativelink` on under Privacy & Security › Local Network; remove stale `nativelink` rows first. Until it is allowed the log shows `No route to host (os error 65)` twice a second.

  3. **Removable volumes / Full Disk Access**, only if the store (`NL_WORKER_DATA`) or a cache is on an external disk: Full Disk Access › **+** › `/Users/brianduff/nativelink/nativelink`. On the Macs with `/Volumes/build-storage`, macOS has also shown removable-volume prompts naming `nativelink` although its store is internal (guess: actions run as its children and touch the output bases); answer **Allow** and check Files and Folders › nativelink › Removable Volumes. A durable pre-grant for this case is not yet worked out. Never grant Full Disk Access to a shell or interpreter.

- [ ] Start the worker {#j6 who=claude hosts=mac}

  At a moment with nothing running in the `mono` pipelines (it takes real actions as soon as it registers):

  ```sh
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.brianduff.nativelink.plist
  sleep 10; grep -a 'Worker registered with scheduler' ~/Library/Logs/nativelink/nativelink.log | tail -1 | cut -c1-160
  tail -n 20 ~/Library/Logs/nativelink/nativelink.log | grep -ac 'os error 65'
  ```

  Expect a `Worker registered` line, then `0`.

- [ ] Gate: a build on `<host>` alone {#j7 who=claude hosts=mac}

  From a mono checkout of main on the laptop. `worker-host` is part of each action's cache key, so these actions really execute there.

  ```sh
  bazel test //tools/test-sandbox/... --nocache_test_results --remote_default_exec_properties=worker-host=<host> 2>&1 | tail -6
  bazel build //tools/boss/engine/core:engine --remote_default_exec_properties=worker-host=<host> 2>&1 | tail -4
  # On <host>
  grep -acE 'Library not loaded|executable-variant copy failed|clonefile unavailable for executables|not installed here' ~/Library/Logs/nativelink/nativelink.log
  ps axo pcpu,comm -r | head -5
  ```

  Expect both to pass remotely, `0` from the grep, and no `syspolicyd`/`XprotectService` near the top.

- [ ] Add the host to the release inventory {#j8 who=laptop hosts=mac}

  (a PR to mono). Add an object to `tools/remote-execution/nativelink/release/hosts.json` with `name`, `platform: darwin-arm64`, `user`, `home`, `hub_host: rbe.local`, the live `slots`, `store_cap`, `data`, and `log_max_bytes`/`log_backups` as the other Macs. Authorize the deploy key (`NATIVELINK_DEPLOY_SSH_KEY`'s public half) in `~/.ssh/authorized_keys`, add the host's verified SSH host key to the `NATIVELINK_DEPLOY_KNOWN_HOSTS` Buildkite secret (never from an unverified `ssh-keyscan`), and allow remote forwarding of loopback ports 19781/19782. The same PR adds the host to Prometheus (K6). Run `bazel test //tools/remote-execution:release_test //tools/remote-execution/prometheus:prometheus_test`.

- [ ] Tell the hub to expect this worker {#j9 who=claude hosts=mac}

  On headcrash. The health check and the connected-workers alert compare against `NL_HEALTH_EXPECTED_WORKERS` in `~/nativelink-macos-hub/hub.env` (12 on 2026-12-09: eight Macs, four Linux workers). Raise it by one, then restart the slots exporter (it reads `hub.env` at start; the hub itself is not touched):

  ```sh
  cd ~/nativelink-macos-hub && cp -p hub.env hub.env.bak-$(date +%Y%m%d-%H%M)
  sed -i 's/^NL_HEALTH_EXPECTED_WORKERS=.*/NL_HEALTH_EXPECTED_WORKERS=<new count>/' hub.env
  export XDG_RUNTIME_DIR=/run/user/$(id -u); systemctl --user restart nativelink-worker-slots-exporter.service
  set -a; . ./hub.env; set +a; ./hub-health.sh --journal-unit nativelink-macos-hub.service
  ```

### Linux

- [ ] Let the worker's user services start at boot {#j10 who=claude hosts=linux}

  The worker and the sandbox units are systemd **user** units of `bduff`; without lingering they start only when someone logs in.

  ```sh
  sudo loginctl enable-linger bduff
  loginctl show-user bduff -p Linger
  ```

- [ ] Fetch the Linux worker binary {#j11 who=claude hosts=linux}

  `linux-x86_64.tar.gz` (+ `.sha256`) from the same release build as J1, built on Ubuntu 26.04 x86_64 against the host libc. Install as `~/nativelink/nativelink` and check `nativelink 1.8.6+stale-entry`. Do not use the upstream musl release tarball for a worker: it cannot resolve `.local` names and never registers. A new libc baseline needs its own builder.

- [ ] Install the action sandbox and its sync units {#j12 who=claude hosts=linux}

  The worker runs every action through `~/nativelink/action-sandbox.sh` (bubblewrap); `ci-remote-linux` sends tests to any Linux worker on the strength of it. A worker without it must never register with the hub. The script must be identical to `tools/test-sandbox/linux_remote_action_sandbox.sh` on main (it carries the `bwrap --chdir` fix of December 2026). Install the sync timer and status reporter from a main checkout, as `.buildkite/linux-agents-runbook.md`, "Automatic Linux sandbox sync and drift reporting", describes:

  ```sh
  checkout=<absolute path to a main checkout>; private_ip=<this host's LAN IPv4>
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

  Manual fallback: `install -m 755 "$checkout/tools/test-sandbox/linux_remote_action_sandbox.sh" ~/nativelink/action-sandbox.sh`. (As of 2026-12-09 the sync units are not installed on any Linux worker, so the copies are maintained by hand: the `bwrap --chdir` fix was installed on zoologist, empiricist and headcrash on 2026-12-01, and is unconfirmed on diziet. Installing the units is the intended state.)

- [ ] Write `worker.json5` for this host {#j13 who=claude hosts=linux}

  Start from `nativelink/headcrash-worker/worker.json5` and make the same substitutions `release/config.py` makes: store path (`/mnt/ssd/nativelink-linux-worker/v1.8` → this host's data path), `headcrash` → `<host>` (worker name and `worker-host`), `max_inflight_tasks` and `cpu_count` → slots, `max_bytes`, and `127.0.0.1` → `rbe.local`. Keep `OSFamily: linux`, the `entrypoint` and `additional_environment`. This first copy is the only hand copy; afterwards the rollout renders it from `hosts.json`.

- [ ] Install the user unit and a memory cap {#j14 who=claude hosts=linux}

  Copy `nativelink/headcrash-worker/nativelink-worker.service` and the `60-v1.8.conf` drop-in, then write a `memory.conf` sized for this host's RAM so a burst of compiles is killed inside the worker's cgroup, not the agent or the OS (headcrash: `MemoryHigh=32G`, `MemoryMax=36G`, `OOMScoreAdjust=300` on ~61 GiB; do not copy those numbers to a smaller host).

  ```sh
  W=<checkout>/tools/remote-execution/nativelink/headcrash-worker
  install -m 644 $W/nativelink-worker.service ~/.config/systemd/user/
  mkdir -p ~/.config/systemd/user/nativelink-worker.service.d
  install -m 644 $W/nativelink-worker.service.d/60-v1.8.conf ~/.config/systemd/user/nativelink-worker.service.d/
  printf '[Service]\nMemoryHigh=<n>G\nMemoryMax=<m>G\nOOMScoreAdjust=300\n' > ~/.config/systemd/user/nativelink-worker.service.d/memory.conf
  systemctl --user daemon-reload
  ```

- [ ] Add the host to every Linux agent's sandbox map, then start the worker {#j15 who=claude hosts=linux}

  Add `"<host>":"http://<private ip>:9787/sandbox"` to `CI_LINUX_SANDBOX_STATUS_URLS` in `/etc/buildkite-agent/hooks/environment` on every Linux agent (when that variable is in use), then:

  ```sh
  systemctl --user enable --now nativelink-worker.service
  journalctl --user -u nativelink-worker -n 20 --no-pager | grep 'Worker registered with scheduler'
  ```

- [ ] Gate: run the per-worker sandbox gate {#j16 who=claude hosts=linux}

  From `tools/test-sandbox/README.md`, "Remote execution on Linux workers", pinned with `--remote_default_exec_properties=worker-host=<host>` together with the `ci-remote-linux` flags (`OSFamily=linux` must stay).

- [ ] Add the host to `release/hosts.json` and raise `NL_HEALTH_EXPECTED_WORKERS` {#j17 who=laptop hosts=linux}

  As J8 and J9, with `platform: linux-x86_64`, `user: bduff`, `hub_host: rbe.local`, `remote_cache_compression: true`.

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
  /usr/libexec/PlistBuddy -c "Set :EnvironmentVariables:LISTEN $(tailscale ip -4):45876" ~/Library/LaunchAgents/dev.dubh.beszel-agent.plist
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.dubh.beszel-agent.plist
  ```

  If a Mac has an external build disk, add it to the plist's `EXTRA_FILESYSTEMS` so Beszel charts it.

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
  /usr/bin/python3 ~/mono-re/tools/remote-execution/nativelink/install-volume-probe.py \
    --worker-plist ~/Library/LaunchAgents/com.brianduff.nativelink.plist \
    --bazelrc ~/mono-re/.ci.bazelrc --listen-address "$(tailscale ip -4)"
  curl --max-time 8 -fsS -X POST http://127.0.0.1:9111/check; echo
  ```

  Note `~/mono-re` is a sparse checkout of `tools/remote-execution`; add `.ci.bazelrc` to it (`git -C ~/mono-re sparse-checkout add /.ci.bazelrc`) or pass an agent checkout's copy. If jobs on the host fail at once with a volume message, read `~/Library/Logs/nativelink-volume/probe.log` and the README section "Mac worker volume stalls".

- [ ] Add the host to Prometheus {#k6 who=laptop hosts=mac}

  (a PR to mono, together with J8). In `tools/remote-execution/prometheus/prometheus.yml` add the host's Tailscale IPv4 to the `node` job (`:9100`, labels `instance: <host>`, `platform: macos`, `pool: macos`, `worker_id: <host>`), to `nativelink-volume` (`:9111`) and to `fseventsd` (`:9112`) with `instance: <host>`. `validate.py` requires the inventory to match `release/hosts.json`. Run `bazel test //tools/remote-execution/prometheus:prometheus_test`; after merge Buildkite publishes the config to headcrash. Do this after K3–K5 so no target exists before its exporter (the volume and fseventsd rules alert on missing data).

- [ ] Confirm the targets are up {#k7 who=claude hosts=mac}

  On headcrash: `curl -s 'http://127.0.0.1:9090/api/v1/targets?state=active'` shows `node`, `nativelink-volume` and `fseventsd` `up` for `<host>`, and the host appears on the NativeLink Workers and Mac fseventsd dashboards in Grafana (`http://headcrash:3000`).

### Linux

- [ ] Install the Beszel agent {#k8 who=claude hosts=linux}

  Copy the binary and its three units from an existing Linux host (they carry the hub's public key and the daily self-update timer), then set this host's listen address and extra filesystems:

  ```sh
  # Laptop
  ssh -n diziet 'tar -C / -cf - opt/beszel-agent/beszel-agent etc/systemd/system/beszel-agent.service etc/systemd/system/beszel-agent-update.service etc/systemd/system/beszel-agent-update.timer' | ssh <host> 'sudo tar -C / -xf - --no-same-owner'
  # On <host>
  id beszel >/dev/null 2>&1 || sudo useradd --system --home-dir /nonexistent --shell /bin/false beszel
  sudo chown -R beszel:beszel /opt/beszel-agent
  sudo mkdir -p /etc/systemd/system/beszel-agent.service.d
  printf '[Unit]\nAfter=tailscaled.service\n\n[Service]\nEnvironment="LISTEN=%s:45876"\nEnvironment="EXTRA_FILESYSTEMS=/mnt/ssd__ssd"\n' "$(tailscale ip -4)" | sudo tee /etc/systemd/system/beszel-agent.service.d/override.conf
  sudo systemctl daemon-reload && sudo systemctl enable --now beszel-agent beszel-agent-update.timer
  ```

- [ ] Add the host to Beszel {#k9 who=browser hosts=linux}

  As K2.

- [ ] Install node_exporter {#k10 who=claude hosts=linux}

  As a system unit bound to the Tailscale address, with a drop-in that waits for Tailscale and keeps retrying:

  ```sh
  sudo bash <checkout>/tools/remote-execution/node_exporter/setup-ubuntu.sh --mode worker
  curl -fsS "http://$(tailscale ip -4 | head -n1):9100/metrics" | head -n 5
  ```

  (The older Linux workers still run a user unit `node-exporter.service` on 9100; disable it before running the script on them, as `prometheus/README.md` describes.)

- [ ] Add the host to Prometheus {#k11 who=laptop hosts=linux}

  `node` job entry with `platform: linux`, in the same PR as J17.

## L. Prove it, then lock it down

- [ ] Reboot and check that everything comes back unattended {#l1 who=claude}

  When the agents are idle. Wait two minutes.

  ```sh
  # macOS
  ssh <host> 'stat -f %Su /dev/console; uptime; launchctl list | grep -E "buildkite|nativelink|beszel|node_exporter|fseventsd"; sudo launchctl print system/com.brianduff.fseventsd-watchdog | grep "state ="; tailscale status | head -1; mount | grep /Volumes/; pmset -g | grep -E " sleep|autorestart"; grep -a "Worker registered with scheduler" ~/Library/Logs/nativelink/nativelink.log | tail -1 | cut -c1-60'
  # Linux
  ssh <host> 'export XDG_RUNTIME_DIR=/run/user/$(id -u); uptime; findmnt -no SOURCE,FSTYPE /mnt/ssd; systemctl is-active buildkite-agent beszel-agent tailscaled ufw prometheus-node-exporter | tr "\n" " "; systemctl --user is-active nativelink-worker nativelink-sandbox-status | tr "\n" " "; loginctl show-user bduff -p Linger; systemctl --failed --no-legend | wc -l'
  bk agent list --per-page 100 | jq -r '.[] | select(.name|startswith("<host>")) | [.name,.connection_state] | @tsv'
  ```

  macOS: console owner `brianduff`, eight launchd jobs with a PID (two Buildkite, the worker, the volume probe, Beszel, node_exporter, the fseventsd monitor, SwiftBar's launcher), the watchdog running, external disks mounted, `sleep 0`, a `Worker registered` line stamped after the restart (this is what proves the Local Network grant), and every agent connected. Linux: everything active with nobody logged in, `Linger=yes`, no failed units.

- [ ] Make SSH key-only {#l2 who=claude}

  (optional; needs sudo, so before L3):

  ```sh
  printf 'PasswordAuthentication no\nKbdInteractiveAuthentication no\n' | sudo tee /etc/ssh/sshd_config.d/200-key-only.conf
  sudo sshd -t && echo CONFIG_OK
  ```

- [ ] Remove the setup sudo rule {#l3 who=claude}

  (As of 2026-12-09 headcrash still has its `ci-bootstrap` rule.)

  ```sh
  sudo rm /etc/sudoers.d/ci-bootstrap
  sudo -k; sudo -n true 2>/dev/null || echo "sudo asks for a password again"
  ```

- [ ] Point SSH at the Tailscale name {#l4 who=laptop}

  Remove the `HostName %h.local` line for `<host>` from `~/.ssh/config`, then `ssh <host> hostname`.

## M. Signing certificate for flunge (macOS)

flunge's iOS jobs sign with `Apple Distribution: Brian Duff (6ZYE3S7J62)` from the `brianduff` login keychain (the Buildkite agents run as that user). Copy the existing identity to a new host; do not create a new certificate (Apple limits how many a team can have). It expires on **2027-02-23**; every Mac will need the replacement then. The private key travels as a password-protected `.p12`: get it from the laptop's existing export (`~/Desktop/flunge-dist.p12`, SHA-1 `E0ACF045589D85F8ADE020B771E08BBF89EB9C97`) or export it again from a fleet Mac's Keychain Access over Screen Sharing (login keychain › My Certificates › Export…). The `.p12` password is yours; never store it on a host or in a document. Check a `.p12` before use: `openssl pkcs12 -legacy -in FILE -nokeys -clcerts | openssl x509 -noout -subject -fingerprint -sha1 -enddate`.

- [ ] Copy the export and Apple's intermediate to the host {#m1 who=claude hosts=mac}

  ```sh
  # Laptop
  ssh <host> 'umask 077; cat > ~/apple-distribution.p12' < ~/Desktop/flunge-dist.p12
  # On <host>: Apple WWDR G3 intermediate (a fresh host lacks it; codesign then fails "unable to build chain to self-signed root")
  curl -fsSO https://www.apple.com/certificateauthority/AppleWWDRCAG3.cer
  openssl x509 -inform DER -in AppleWWDRCAG3.cer -noout -subject -fingerprint -sha256
  security import AppleWWDRCAG3.cer -k ~/Library/Keychains/login.keychain-db; rm AppleWWDRCAG3.cer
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

  Expect `codesign rc=0` and `TeamIdentifier=6ZYE3S7J62`. `rc=142` means it waited on a prompt: do M4. `CSSMERR_TP_NOT_TRUSTED` means Apple's WWDR intermediate is missing: redo the second block of M1.

- [ ] Re-authorise the key after every Xcode update {#m4 who=laptop hosts=mac}

  In an SSH session on each Mac, then repeat M3:

  ```sh
  read -s "LOGINPW?login password: "; echo
  K=~/Library/Keychains/login.keychain-db
  security unlock-keychain -p "$LOGINPW" $K
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$LOGINPW" $K >/dev/null; unset LOGINPW
  ```

## N. Keeping hosts current

- [ ] Upgrade workers only through the release pipeline {#n1 who=browser}

  Merge to main, inspect the "NativeLink release" build, and unblock **Roll out NativeLink <version>?**. Never copy a binary into `~/nativelink/nativelink` by hand on a host that is in `hosts.json`. The next approved release also installs the bounded worker log (`com.brianduff.nativelink-log`, 32 MiB × 8) on every Mac.

- [ ] Change slots or store caps through `hosts.json` {#n2 who=laptop}

  A `hosts.json` PR, then a gated rollout. On Linux, install the matching `memory.conf` and `daemon-reload` before approving a slot increase.

- [ ] Re-grant Full Disk Access after `brew upgrade buildkite-agent@3` {#n3 who=screen-sharing hosts=mac}

  Only on a Mac where I7 granted it: the grant names the versioned Cellar path and stops applying after an upgrade.

- [ ] Re-authorise signing after an Xcode update {#n4 who=laptop hosts=mac}

  Run M4 on every Mac, then M3, and re-check J4.

- [ ] Check external disks after a Mac restarts {#n5 who=claude hosts=mac}

  `mount | grep /Volumes/` before trusting the host (F3).

- [ ] After a power cut, power on any Linux host that did not come back {#n6 who=at-mac hosts=linux}

  Every Mac should be back within minutes (`autorestart`, auto-login). A Linux host that is not on the tailnet did not power on: press its button, then check its firmware setting (A8).

- [ ] Change the hub only by the README's procedure {#n7 who=claude hosts=headcrash}

  Config, binary and units on headcrash follow `tools/remote-execution/README.md`, "Installing or updating hub files" and "Updating the hub's binary". A hub restart fails every remote action in flight on both operating systems.

## O. Open remediation (current hosts)

These are one-off fixes for the existing fleet, found in the 2026-12-09 audit; remove a step from this section once it is fixed on every host it lists.

- [ ] Install the fseventsd watchdog on gravitas {#o1 who=claude hosts=gravitas}

  Why: its installer was run without `sudo`, so the root LaunchDaemon and the `CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1` line in the Buildkite agent hook are missing. Run K4 with `sudo`, then verify:

  ```sh
  sudo launchctl print system/com.brianduff.fseventsd-watchdog | grep 'state ='
  /usr/bin/python3 ~/mono-re/tools/remote-execution/fseventsd/install-fseventsd-monitor.py --check
  grep -x 'export CI_MACOS_REQUIRE_FSEVENTSD_WATCHDOG=1' /opt/homebrew/etc/buildkite-agent/hooks/environment
  ```

- [ ] Install the fseventsd watchdog on killingtime {#o2 who=claude hosts=killingtime}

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
  cmp ~/nativelink/action-sandbox.sh <checkout>/tools/test-sandbox/linux_remote_action_sandbox.sh && echo SANDBOX_CURRENT
  grep -c -e '--chdir' ~/nativelink/action-sandbox.sh
  systemctl --user is-active nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  ```

  If any of these fails, install it as in J12, then verify with `curl --fail "http://<private ip>:9787/sandbox"` and the three checks above.

- [ ] Check and install the action sandbox on empiricist {#o5 who=claude hosts=empiricist}

  Why: as O4 (not found by the audit; earlier note says deployed 2026-12-01). Check, and if any check fails install as in J12:

  ```sh
  cmp ~/nativelink/action-sandbox.sh <checkout>/tools/test-sandbox/linux_remote_action_sandbox.sh && echo SANDBOX_CURRENT
  grep -c -e '--chdir' ~/nativelink/action-sandbox.sh
  systemctl --user is-active nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  curl --fail "http://<private ip>:9787/sandbox"
  ```

- [ ] Check and install the action sandbox on zoologist {#o6 who=claude hosts=zoologist}

  Why: as O4 (not found by the audit; earlier note says deployed 2026-12-01). Check, and if any check fails install as in J12:

  ```sh
  cmp ~/nativelink/action-sandbox.sh <checkout>/tools/test-sandbox/linux_remote_action_sandbox.sh && echo SANDBOX_CURRENT
  grep -c -e '--chdir' ~/nativelink/action-sandbox.sh
  systemctl --user is-active nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  curl --fail "http://<private ip>:9787/sandbox"
  ```

- [ ] Check and install the action sandbox on diziet {#o7 who=claude hosts=diziet}

  Why: as O4, and the `bwrap --chdir` fix is unconfirmed here. Do this after O3 brings the host up. Check, and if any check fails install as in J12:

  ```sh
  cmp ~/nativelink/action-sandbox.sh <checkout>/tools/test-sandbox/linux_remote_action_sandbox.sh && echo SANDBOX_CURRENT
  grep -c -e '--chdir' ~/nativelink/action-sandbox.sh
  systemctl --user is-active nativelink-sandbox-sync.timer nativelink-sandbox-status.service
  curl --fail "http://<private ip>:9787/sandbox"
  ```

- [ ] Remove the leftover setup sudo rule on headcrash {#o8 who=claude hosts=headcrash}

  Why: the temporary `ci-bootstrap` rule from setup is still present, leaving passwordless root for the login user. Do L3, then verify:

  ```sh
  ls /etc/sudoers.d
  sudo -l -U brianduff
  ```

  `ci-bootstrap` must not be listed and `sudo -l` must show no `NOPASSWD: ALL`.

- [ ] Move node_exporter to the system unit on empiricist {#o9 who=claude hosts=empiricist}

  Why: it runs as a user unit `node-exporter.service` instead of the system `prometheus-node-exporter.service` the Ubuntu setup script installs. Disable the user unit first, then run K10 (the commands are in `prometheus/README.md`):

  ```sh
  systemctl --user disable --now node-exporter.service
  sudo bash <checkout>/tools/remote-execution/node_exporter/setup-ubuntu.sh --mode worker
  systemctl is-active prometheus-node-exporter.service
  sudo ss -ltnp 'sport = :9100'
  curl -s 'http://headcrash:9090/api/v1/targets?state=active' | grep -o '"instance":"empiricist"[^}]*"health":"[a-z]*"'
  ```

  Port 9100 must be held by `prometheus-node-exporter`, and the Prometheus `node` target for empiricist must be `up`.

- [ ] Move node_exporter to the system unit on zoologist {#o10 who=claude hosts=zoologist}

  Why: as O9. Disable the user unit, run K10, verify:

  ```sh
  systemctl --user disable --now node-exporter.service
  sudo bash <checkout>/tools/remote-execution/node_exporter/setup-ubuntu.sh --mode worker
  systemctl is-active prometheus-node-exporter.service
  sudo ss -ltnp 'sport = :9100'
  curl -s 'http://headcrash:9090/api/v1/targets?state=active' | grep -o '"instance":"zoologist"[^}]*"health":"[a-z]*"'
  ```

  Port 9100 must be held by `prometheus-node-exporter`, and the Prometheus `node` target for zoologist must be `up`.

- [ ] Reclaim orphaned worker storage on headcrash {#o11 who=laptop hosts=headcrash}

  Why: the read-only check on 2026-12-09 at 11:38 PST found `/mnt/ssd` 99% full (590G, 7.1G free), with apparently orphaned `content` (82G) and `content.exec` (13G) beside the active `v1.8` store.

  From the laptop, connect to headcrash with a login that can use `sudo`. Confirm the running worker uses `~/nativelink/worker.json5` (inspect `systemctl --user show nativelink-worker.service -p ExecStart` and its process command line), then check the config and unit files:

  ```sh
  grep -nE "nativelink-linux-worker|content" ~/nativelink/worker.json5
  systemctl --user cat nativelink-worker.service
  sudo grep -RFn -e /mnt/ssd/nativelink-linux-worker/content /etc/systemd/system /usr/lib/systemd/system ~/.config/systemd/user
  sudo lsof +D /mnt/ssd/nativelink-linux-worker/content
  sudo lsof +D /mnt/ssd/nativelink-linux-worker/content.exec
  ```

  Proceed only after confirming the active config points exclusively at `/mnt/ssd/nativelink-linux-worker/v1.8`, no unit references either old directory, and neither `lsof` scan finds open files. Investigate scan errors rather than treating them as no matches. Then remove only the two old directories with `sudo rm -rf -- /mnt/ssd/nativelink-linux-worker/content /mnt/ssd/nativelink-linux-worker/content.exec`. Verify reclaimed space:

  ```sh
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
