# CI worker dependency audit

Audit of the runbook in document order, 2026-12-09. This is a static audit of repository instructions, not an observation of live hosts. Existing step ids are retained; new prerequisites are A0, A12, A13, D9 and F9. OS-specific steps are split by `hosts=`: B1 (mac) / B6 (linux), E4 (mac) / E7 (linux), L1 (mac) / L5 (linux); Linux adds A14, C20 and C21. C13’s package list is unchanged.

Each class is walked separately below. Rows include all applicable named-host remediation for that class; the Hosts column narrows those cases. Every remote setup step inherits B3 SSH and the correct login (`brianduff` on Mac, `bduff` on Linux); every `claude` step additionally requires B4 passwordless sudo. Until L4, the laptop uses the LAN `.local` name (a remote laptop uses A14's tailnet name via B6's `tailnet` route); E establishes the Tailscale address used by monitoring. After L3, maintenance reopens B3/B4 explicitly and closes with L3, or a laptop user supplies sudo interactively. The Prerequisites column lists the additional accounts, tools, storage, files, credentials and service state.

Conditional steps are still ordered: F5/I7 observe the first jobs, J5’s fresh-host network prompt completes during J6, and N is recurring maintenance. New onboarding assumes the existing hub, credential stores, and a reachable copy source established in A0. It does not rebuild the hub. No service is enabled on a production agent queue until its worker, monitoring and (on Mac) signing prerequisites pass.

## mac-studio

| Step | Who            | Hosts        | Prerequisites                                                                                                                                                 |
| ---- | -------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A0   | laptop         | all in class | Laptop tools, SSH key and agent; GitHub/Buildkite credentials; reachable existing hub and copy source. No new-host access yet.                                |
| A1   | at-mac         | all in class | Physical console; macOS Setup Assistant. Creates brianduff and its login keychain.                                                                            |
| A2   | at-mac         | all in class | Physical wired connection to hub LAN; no remote access needed.                                                                                                |
| A3   | at-mac         | all in class | Physical external disk: M4 cache disk; M6 output-base disk; no filesystem assumed yet.                                                                        |
| A4   | at-mac         | all in class | A1 console account; sets initial Bonjour name.                                                                                                                |
| A5   | at-mac         | all in class | A1 console admin; enables SSH, remote-user disk access and Screen Sharing.                                                                                    |
| A6   | at-mac         | all in class | A4/A5 and wired A2; restart activates the LAN name and SSH.                                                                                                   |
| B1   | laptop         | all in class | A0 laptop key/tools; A4–A6 on Mac or A10/A12/C12/A13 on Linux; managed SSH entry uses correct login and LAN name.                                             |
| B2   | laptop         | all in class | B1 reachable SSH; laptop public key and host account password; creates authorized_keys.                                                                       |
| B3   | laptop         | all in class | B2 authorized key and SSH config; verifies passwordless login as correct user.                                                                                |
| B4   | laptop         | all in class | B3 login plus account sudo password via laptop TTY; creates temporary ci-bootstrap grant, verifies sudo -n.                                                   |
| B5   | claude         | all in class | B4 Mac admin; scutil and shell dotfile; establishes stable hostname/Homebrew SSH path before brew exists.                                                     |
| C1   | claude         | all in class | B3/B4; native macOS hardware, FileVault and disk tools.                                                                                                       |
| C2   | laptop         | all in class | C1 OS version, B3/B4 and Internet; laptop handles reboot and reconnect.                                                                                       |
| C3   | laptop         | all in class | A1 admin/FileVault credentials; B3 and laptop TTY; decryption must finish before auto-login.                                                                  |
| C4   | screen-sharing | all in class | C3 FileVault off; console/Screen Sharing from A5; account password. Establishes GUI session after reboot.                                                     |
| C5   | claude         | all in class | B4 sudo and native pmset; sets unattended power policy.                                                                                                       |
| C6   | claude         | all in class | A2 wired default route and B4; disables Wi-Fi only after wired IPv4 works.                                                                                    |
| C7   | claude         | all in class | B4 sudo; native defaults; sets software-update policy.                                                                                                        |
| C8   | claude         | all in class | B4 sudo; mdutil; F later covers disks not mounted yet.                                                                                                        |
| C9   | claude         | all in class | B4 sudo; native defaults/systemsetup; time zone and background settings.                                                                                      |
| C10  | claude         | all in class | A0 laptop access to a configured Mac distinct from target; C4 GUI wallpaper store; native plutil/defaults.                                                    |
| D1   | claude         | all in class | B4, B5 PATH and Internet; installs Homebrew/CLT and creates LaunchAgents directory.                                                                           |
| D2   | claude         | all in class | D1 Homebrew/CLT; installs Bazelisk, GitHub CLI, git, Node, Beszel, Tailscale and Buildkite binary.                                                            |
| D3   | claude         | all in class | A0 laptop/source SSH and D2 tools; creates jj config parent on target.                                                                                        |
| D4   | claude         | all in class | D1/D2, C4 GUI, writable user LaunchAgents/plugin directories; installs SwiftBar before starting its job.                                                      |
| D5   | claude         | all in class | D2 git and public HTTPS; internal home disk. Creates main sparse checkout plus root .ci.bazelrc for installers.                                               |
| E1   | claude         | all in class | D2 Homebrew Tailscale and B4; root daemon/socket.                                                                                                             |
| E2   | browser        | all in class | E1 daemon, B4 and human tailnet login; records hostname/address and operator.                                                                                 |
| E3   | browser        | all in class | E2 or E6 joined node; tailnet administrator browser; laptop Python/SSH from A0/B3.                                                                            |
| E4   | claude         | all in class | E joined tailnet; A0 existing hub/alias; wired LAN and mDNS; curl/nc native on Mac or C13 on Linux.                                                           |
| F1   | claude         | all in class | B4 and internal APFS; Mac Studio/M6 only. Creates/retains owned quota volume at /Volumes/ssd.                                                                 |
| F2   | claude         | all in class | F1 or F9 owned /Volumes/ssd and F4 symlink when applicable; user creates caches and markers only after storage is ready.                                      |
| F5   | screen-sharing | all in class | F3/F4/F9 storage and A5 Screen Sharing; monitor prompts during first I/J jobs, not an independent completed pre-grant.                                        |
| G1   | claude         | all in class | D1 CLT/tar, A0 source Xcodes and forwarded laptop SSH agent; writable /Applications and disk headroom from F.                                                 |
| G2   | claude         | all in class | G1 bundles, B4 sudo and C4 GUI/LaunchServices; licenses and registers both versions.                                                                          |
| G3   | claude         | all in class | G2 Xcode and Internet/disk headroom; optional runtime only if pipeline needs it.                                                                              |
| H1   | claude         | all in class | B2 .ssh and D2 git/SSH; generates Mac GitHub key only if missing; records GitHub host key.                                                                    |
| H2   | laptop         | all in class | H1 public key and A0 laptop GitHub key-management scope.                                                                                                      |
| H3   | claude         | all in class | H2 key authorized at GitHub and D2 git; verifies repo access before agent starts.                                                                             |
| H4   | screen-sharing | all in class | D2 gh and C4 GUI/login keychain; human OAuth login stores credential for GUI agent jobs.                                                                      |
| I1   | laptop         | all in class | A0 Buildkite token UI and B3 SSH; securely stages token on Mac.                                                                                               |
| I2   | claude         | all in class | D2 Buildkite, I1 token (or existing config on rerun), H3/H4, F storage; creates configs/directories with class-specific spawn counts.                         |
| I3   | claude         | all in class | I2 hook directory; E4 Tailscale hub route. Watchdog flag can be written before K4, but no job starts until K4/K5.                                             |
| I4   | claude         | all in class | I2 configs and D1 directories; stages validated plists outside LaunchAgents to prevent early login startup.                                                   |
| J1   | laptop         | all in class | A0 laptop Buildkite artifacts/SSH; D5 bundle unpacker/Python; checksum and signed bundle staged internally.                                                   |
| J2   | claude         | all in class | J1 bundle, D5 verifying installer, B4 and Apple certificate Internet; installs signature chain and binary while unloaded.                                     |
| J3   | claude         | all in class | J2 binary/directories, D5 templates, F writable store, J slot budget; writes plist/config/bootstrap inventory using parsed values.                            |
| J4   | claude         | all in class | J3 wrapper/strict marker and G1/G2 Xcodes; verifies SDK paths before actions.                                                                                 |
| J5   | screen-sharing | all in class | J2 signed identity, J3 config, G2 developer setup and A5/C4 GUI; fresh-host network prompt completed jointly with J6.                                         |
| J6   | claude         | all in class | J3/J4, J5 human watching GUI, E4 LAN hub, F storage; only starts when pipelines are idle.                                                                     |
| J7   | laptop         | all in class | J6 registration and A0 laptop main checkout/Bazel; pins worker routing and inspects worker logs.                                                              |
| K1   | claude         | all in class | D2 Beszel, C4 GUI, E tailnet IP, F disks, A0 reachable Mac source, D1 LaunchAgents directory; set listen/disks before load.                                   |
| K2   | browser        | all in class | K1 listening agent; human Beszel hub browser access via tailnet.                                                                                              |
| K3   | claude         | all in class | D5 checkout, D2 brew, E IP, C4 GUI; installer supplies exporter binary/job before monitoring registration.                                                    |
| K4   | claude         | all in class | D5 installer/Python, B4 root watchdog permission, E IP, I3 hook path; installs watchdog and verifies before I5.                                               |
| K5   | claude         | all in class | J3 worker plist/store, I4 prepared agent paths, I2 hooks, D5 root .ci.bazelrc, F disks and E IP; installs probe/hooks before I5.                              |
| J8   | laptop         | all in class | J7 worker gate and K3–K5 exporters; laptop repo, bootstrap record, deploy public key, verified host key and secret UI. Prepares combined PR; K6 publishes it. |
| K6   | laptop         | all in class | J8 inventory draft and K3–K5 live exporters; laptop Python/Bazel and repo; publish combined PR, wait for monitoring deployment.                               |
| J9   | laptop         | all in class | K6 merged inventory/monitoring; laptop existing hub-owner SSH/user systemd; set total count, restart exporter only.                                           |
| K7   | claude         | all in class | K6 monitoring deployment and J9 expected count; A0 existing hub access to Prometheus/Grafana.                                                                 |
| M1   | laptop         | all in class | A0 laptop protected p12 export, B3 transfer, C4 login keychain; download intermediate but defer import until M2 unlocks keychain.                             |
| M2   | laptop         | all in class | M1 p12/intermediate, human export/login passwords, writable login keychain; unlock before imports and partition-list update.                                  |
| M3   | claude         | all in class | M2 signing identity/authorization, C4 GUI and D1 LaunchAgents directory; one-shot GUI signing proof before macOS production agent starts.                     |
| M4   | laptop         | all in class | M2 identity and human login password; conditional reauthorization after Xcode changes, followed by M3.                                                        |
| I7   | screen-sharing | all in class | A5/C4 Screen Sharing, D2 actual versioned Buildkite binary; only if named by prompt during I5; monitor with F5.                                               |
| I5   | laptop         | all in class | I2–I4, H3/H4, G2, J7, K4/K5 and M3; laptop Buildkite credentials; installs staged test plist, smoke build before I6.                                          |
| I6   | claude         | all in class | I5 passing smoke, M3 signing and idle test agents; activates both queues after prerequisites.                                                                 |
| L1   | claude         | all in class | Agents/workers/monitoring already configured and idle; B4 reboot sudo, C4 Mac auto-login or J10 Linux lingering; laptop validates after restart.              |
| L2   | claude         | all in class | B2/B3 working key login, B4 sudo and sshd; validate effective key-only config and second connection before removing setup sudo.                               |
| L3   | claude         | all in class | L1/L2 completed plus all setup requiring sudo; removes grant, verifies no unattended root access remains.                                                     |
| L4   | laptop         | all in class | E joined tailnet, L1 successful reboot, B1 managed laptop SSH entry; switch to tailnet FQDN and verify key login.                                             |
| N1   | browser        | all in class | Merged main release build, existing inventory/deploy credentials and human Buildkite approval; no local host mutation.                                        |
| N2   | laptop         | all in class | Existing inventory and laptop repo; Linux memory cap updated via human sudo before approved slot increase; gated release applies changes.                     |
| N3   | screen-sharing | all in class | Existing I7 grant and updated versioned binary; human GUI re-grants only if required.                                                                         |
| N4   | laptop         | all in class | New Xcode installed, M2 identity; human M4 authorization, then M3/J4 verification; reopen B4 window for agent maintenance.                                    |
| N5   | claude         | all in class | B3 SSH (L4 tailnet); mounted F disks after restart; reopen B4 window for agent maintenance, then remove it.                                                   |
| O1   | laptop         | gravitas     | gravitas SSH, human sudo after L3, D5 checkout; K4 installer repairs missing root watchdog before verification.                                               |
| O2   | laptop         | killingtime  | killingtime SSH, human sudo after L3, D5 checkout; K4 installer repairs missing root watchdog before verification.                                            |

## m6-mini

| Step | Who            | Hosts        | Prerequisites                                                                                                                                                 |
| ---- | -------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A0   | laptop         | all in class | Laptop tools, SSH key and agent; GitHub/Buildkite credentials; reachable existing hub and copy source. No new-host access yet.                                |
| A1   | at-mac         | all in class | Physical console; macOS Setup Assistant. Creates brianduff and its login keychain.                                                                            |
| A2   | at-mac         | all in class | Physical wired connection to hub LAN; no remote access needed.                                                                                                |
| A3   | at-mac         | all in class | Physical external disk: M4 cache disk; M6 output-base disk; no filesystem assumed yet.                                                                        |
| A4   | at-mac         | all in class | A1 console account; sets initial Bonjour name.                                                                                                                |
| A5   | at-mac         | all in class | A1 console admin; enables SSH, remote-user disk access and Screen Sharing.                                                                                    |
| A6   | at-mac         | all in class | A4/A5 and wired A2; restart activates the LAN name and SSH.                                                                                                   |
| B1   | laptop         | all in class | A0 laptop key/tools; A4–A6 on Mac or A10/A12/C12/A13 on Linux; managed SSH entry uses correct login and LAN name.                                             |
| B2   | laptop         | all in class | B1 reachable SSH; laptop public key and host account password; creates authorized_keys.                                                                       |
| B3   | laptop         | all in class | B2 authorized key and SSH config; verifies passwordless login as correct user.                                                                                |
| B4   | laptop         | all in class | B3 login plus account sudo password via laptop TTY; creates temporary ci-bootstrap grant, verifies sudo -n.                                                   |
| B5   | claude         | all in class | B4 Mac admin; scutil and shell dotfile; establishes stable hostname/Homebrew SSH path before brew exists.                                                     |
| C1   | claude         | all in class | B3/B4; native macOS hardware, FileVault and disk tools.                                                                                                       |
| C2   | laptop         | all in class | C1 OS version, B3/B4 and Internet; laptop handles reboot and reconnect.                                                                                       |
| C3   | laptop         | all in class | A1 admin/FileVault credentials; B3 and laptop TTY; decryption must finish before auto-login.                                                                  |
| C4   | screen-sharing | all in class | C3 FileVault off; console/Screen Sharing from A5; account password. Establishes GUI session after reboot.                                                     |
| C5   | claude         | all in class | B4 sudo and native pmset; sets unattended power policy.                                                                                                       |
| C6   | claude         | all in class | A2 wired default route and B4; disables Wi-Fi only after wired IPv4 works.                                                                                    |
| C7   | claude         | all in class | B4 sudo; native defaults; sets software-update policy.                                                                                                        |
| C8   | claude         | all in class | B4 sudo; mdutil; F later covers disks not mounted yet.                                                                                                        |
| C9   | claude         | all in class | B4 sudo; native defaults/systemsetup; time zone and background settings.                                                                                      |
| C10  | claude         | all in class | A0 laptop access to a configured Mac distinct from target; C4 GUI wallpaper store; native plutil/defaults.                                                    |
| D1   | claude         | all in class | B4, B5 PATH and Internet; installs Homebrew/CLT and creates LaunchAgents directory.                                                                           |
| D2   | claude         | all in class | D1 Homebrew/CLT; installs Bazelisk, GitHub CLI, git, Node, Beszel, Tailscale and Buildkite binary.                                                            |
| D3   | claude         | all in class | A0 laptop/source SSH and D2 tools; creates jj config parent on target.                                                                                        |
| D4   | claude         | all in class | D1/D2, C4 GUI, writable user LaunchAgents/plugin directories; installs SwiftBar before starting its job.                                                      |
| D5   | claude         | all in class | D2 git and public HTTPS; internal home disk. Creates main sparse checkout plus root .ci.bazelrc for installers.                                               |
| E1   | claude         | all in class | D2 Homebrew Tailscale and B4; root daemon/socket.                                                                                                             |
| E2   | browser        | all in class | E1 daemon, B4 and human tailnet login; records hostname/address and operator.                                                                                 |
| E3   | browser        | all in class | E2 or E6 joined node; tailnet administrator browser; laptop Python/SSH from A0/B3.                                                                            |
| E4   | claude         | all in class | E joined tailnet; A0 existing hub/alias; wired LAN and mDNS; curl/nc native on Mac or C13 on Linux.                                                           |
| F3   | laptop         | all in class | A3 external disk plan and B3; laptop TTY sudo; configures automount before external paths are used.                                                           |
| F1   | claude         | all in class | B4 and internal APFS; Mac Studio/M6 only. Creates/retains owned quota volume at /Volumes/ssd.                                                                 |
| F4   | laptop         | all in class | A3 disk and F3 automount; M6 build-storage or zakalwe F9 ssd; laptop sudo; empty new output-base directory before F2 markers.                                 |
| F2   | claude         | all in class | F1 or F9 owned /Volumes/ssd and F4 symlink when applicable; user creates caches and markers only after storage is ready.                                      |
| F5   | screen-sharing | all in class | F3/F4/F9 storage and A5 Screen Sharing; monitor prompts during first I/J jobs, not an independent completed pre-grant.                                        |
| G1   | claude         | all in class | D1 CLT/tar, A0 source Xcodes and forwarded laptop SSH agent; writable /Applications and disk headroom from F.                                                 |
| G2   | claude         | all in class | G1 bundles, B4 sudo and C4 GUI/LaunchServices; licenses and registers both versions.                                                                          |
| G3   | claude         | all in class | G2 Xcode and Internet/disk headroom; optional runtime only if pipeline needs it.                                                                              |
| H1   | claude         | all in class | B2 .ssh and D2 git/SSH; generates Mac GitHub key only if missing; records GitHub host key.                                                                    |
| H2   | laptop         | all in class | H1 public key and A0 laptop GitHub key-management scope.                                                                                                      |
| H3   | claude         | all in class | H2 key authorized at GitHub and D2 git; verifies repo access before agent starts.                                                                             |
| H4   | screen-sharing | all in class | D2 gh and C4 GUI/login keychain; human OAuth login stores credential for GUI agent jobs.                                                                      |
| I1   | laptop         | all in class | A0 Buildkite token UI and B3 SSH; securely stages token on Mac.                                                                                               |
| I2   | claude         | all in class | D2 Buildkite, I1 token (or existing config on rerun), H3/H4, F storage; creates configs/directories with class-specific spawn counts.                         |
| I3   | claude         | all in class | I2 hook directory; E4 Tailscale hub route. Watchdog flag can be written before K4, but no job starts until K4/K5.                                             |
| I4   | claude         | all in class | I2 configs and D1 directories; stages validated plists outside LaunchAgents to prevent early login startup.                                                   |
| J1   | laptop         | all in class | A0 laptop Buildkite artifacts/SSH; D5 bundle unpacker/Python; checksum and signed bundle staged internally.                                                   |
| J2   | claude         | all in class | J1 bundle, D5 verifying installer, B4 and Apple certificate Internet; installs signature chain and binary while unloaded.                                     |
| J3   | claude         | all in class | J2 binary/directories, D5 templates, F writable store, J slot budget; writes plist/config/bootstrap inventory using parsed values.                            |
| J4   | claude         | all in class | J3 wrapper/strict marker and G1/G2 Xcodes; verifies SDK paths before actions.                                                                                 |
| J5   | screen-sharing | all in class | J2 signed identity, J3 config, G2 developer setup and A5/C4 GUI; fresh-host network prompt completed jointly with J6.                                         |
| J6   | claude         | all in class | J3/J4, J5 human watching GUI, E4 LAN hub, F storage; only starts when pipelines are idle.                                                                     |
| J7   | laptop         | all in class | J6 registration and A0 laptop main checkout/Bazel; pins worker routing and inspects worker logs.                                                              |
| K1   | claude         | all in class | D2 Beszel, C4 GUI, E tailnet IP, F disks, A0 reachable Mac source, D1 LaunchAgents directory; set listen/disks before load.                                   |
| K2   | browser        | all in class | K1 listening agent; human Beszel hub browser access via tailnet.                                                                                              |
| K3   | claude         | all in class | D5 checkout, D2 brew, E IP, C4 GUI; installer supplies exporter binary/job before monitoring registration.                                                    |
| K4   | claude         | all in class | D5 installer/Python, B4 root watchdog permission, E IP, I3 hook path; installs watchdog and verifies before I5.                                               |
| K5   | claude         | all in class | J3 worker plist/store, I4 prepared agent paths, I2 hooks, D5 root .ci.bazelrc, F disks and E IP; installs probe/hooks before I5.                              |
| J8   | laptop         | all in class | J7 worker gate and K3–K5 exporters; laptop repo, bootstrap record, deploy public key, verified host key and secret UI. Prepares combined PR; K6 publishes it. |
| K6   | laptop         | all in class | J8 inventory draft and K3–K5 live exporters; laptop Python/Bazel and repo; publish combined PR, wait for monitoring deployment.                               |
| J9   | laptop         | all in class | K6 merged inventory/monitoring; laptop existing hub-owner SSH/user systemd; set total count, restart exporter only.                                           |
| K7   | claude         | all in class | K6 monitoring deployment and J9 expected count; A0 existing hub access to Prometheus/Grafana.                                                                 |
| M1   | laptop         | all in class | A0 laptop protected p12 export, B3 transfer, C4 login keychain; download intermediate but defer import until M2 unlocks keychain.                             |
| M2   | laptop         | all in class | M1 p12/intermediate, human export/login passwords, writable login keychain; unlock before imports and partition-list update.                                  |
| M3   | claude         | all in class | M2 signing identity/authorization, C4 GUI and D1 LaunchAgents directory; one-shot GUI signing proof before macOS production agent starts.                     |
| M4   | laptop         | all in class | M2 identity and human login password; conditional reauthorization after Xcode changes, followed by M3.                                                        |
| I7   | screen-sharing | all in class | A5/C4 Screen Sharing, D2 actual versioned Buildkite binary; only if named by prompt during I5; monitor with F5.                                               |
| I5   | laptop         | all in class | I2–I4, H3/H4, G2, J7, K4/K5 and M3; laptop Buildkite credentials; installs staged test plist, smoke build before I6.                                          |
| I6   | claude         | all in class | I5 passing smoke, M3 signing and idle test agents; activates both queues after prerequisites.                                                                 |
| L1   | claude         | all in class | Agents/workers/monitoring already configured and idle; B4 reboot sudo, C4 Mac auto-login or J10 Linux lingering; laptop validates after restart.              |
| L2   | claude         | all in class | B2/B3 working key login, B4 sudo and sshd; validate effective key-only config and second connection before removing setup sudo.                               |
| L3   | claude         | all in class | L1/L2 completed plus all setup requiring sudo; removes grant, verifies no unattended root access remains.                                                     |
| L4   | laptop         | all in class | E joined tailnet, L1 successful reboot, B1 managed laptop SSH entry; switch to tailnet FQDN and verify key login.                                             |
| N1   | browser        | all in class | Merged main release build, existing inventory/deploy credentials and human Buildkite approval; no local host mutation.                                        |
| N2   | laptop         | all in class | Existing inventory and laptop repo; Linux memory cap updated via human sudo before approved slot increase; gated release applies changes.                     |
| N3   | screen-sharing | all in class | Existing I7 grant and updated versioned binary; human GUI re-grants only if required.                                                                         |
| N4   | laptop         | all in class | New Xcode installed, M2 identity; human M4 authorization, then M3/J4 verification; reopen B4 window for agent maintenance.                                    |
| N5   | claude         | all in class | B3 SSH (L4 tailnet); mounted F disks after restart; reopen B4 window for agent maintenance, then remove it.                                                   |

## m4-mini

| Step | Who            | Hosts        | Prerequisites                                                                                                                                                 |
| ---- | -------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A0   | laptop         | all in class | Laptop tools, SSH key and agent; GitHub/Buildkite credentials; reachable existing hub and copy source. No new-host access yet.                                |
| A1   | at-mac         | all in class | Physical console; macOS Setup Assistant. Creates brianduff and its login keychain.                                                                            |
| A2   | at-mac         | all in class | Physical wired connection to hub LAN; no remote access needed.                                                                                                |
| A3   | at-mac         | all in class | Physical external disk: M4 cache disk; M6 output-base disk; no filesystem assumed yet.                                                                        |
| A4   | at-mac         | all in class | A1 console account; sets initial Bonjour name.                                                                                                                |
| A5   | at-mac         | all in class | A1 console admin; enables SSH, remote-user disk access and Screen Sharing.                                                                                    |
| A6   | at-mac         | all in class | A4/A5 and wired A2; restart activates the LAN name and SSH.                                                                                                   |
| B1   | laptop         | all in class | A0 laptop key/tools; A4–A6 on Mac or A10/A12/C12/A13 on Linux; managed SSH entry uses correct login and LAN name.                                             |
| B2   | laptop         | all in class | B1 reachable SSH; laptop public key and host account password; creates authorized_keys.                                                                       |
| B3   | laptop         | all in class | B2 authorized key and SSH config; verifies passwordless login as correct user.                                                                                |
| B4   | laptop         | all in class | B3 login plus account sudo password via laptop TTY; creates temporary ci-bootstrap grant, verifies sudo -n.                                                   |
| B5   | claude         | all in class | B4 Mac admin; scutil and shell dotfile; establishes stable hostname/Homebrew SSH path before brew exists.                                                     |
| C1   | claude         | all in class | B3/B4; native macOS hardware, FileVault and disk tools.                                                                                                       |
| C2   | laptop         | all in class | C1 OS version, B3/B4 and Internet; laptop handles reboot and reconnect.                                                                                       |
| C3   | laptop         | all in class | A1 admin/FileVault credentials; B3 and laptop TTY; decryption must finish before auto-login.                                                                  |
| C4   | screen-sharing | all in class | C3 FileVault off; console/Screen Sharing from A5; account password. Establishes GUI session after reboot.                                                     |
| C5   | claude         | all in class | B4 sudo and native pmset; sets unattended power policy.                                                                                                       |
| C6   | claude         | all in class | A2 wired default route and B4; disables Wi-Fi only after wired IPv4 works.                                                                                    |
| C7   | claude         | all in class | B4 sudo; native defaults; sets software-update policy.                                                                                                        |
| C8   | claude         | all in class | B4 sudo; mdutil; F later covers disks not mounted yet.                                                                                                        |
| C9   | claude         | all in class | B4 sudo; native defaults/systemsetup; time zone and background settings.                                                                                      |
| C10  | claude         | all in class | A0 laptop access to a configured Mac distinct from target; C4 GUI wallpaper store; native plutil/defaults.                                                    |
| D1   | claude         | all in class | B4, B5 PATH and Internet; installs Homebrew/CLT and creates LaunchAgents directory.                                                                           |
| D2   | claude         | all in class | D1 Homebrew/CLT; installs Bazelisk, GitHub CLI, git, Node, Beszel, Tailscale and Buildkite binary.                                                            |
| D3   | claude         | all in class | A0 laptop/source SSH and D2 tools; creates jj config parent on target.                                                                                        |
| D4   | claude         | all in class | D1/D2, C4 GUI, writable user LaunchAgents/plugin directories; installs SwiftBar before starting its job.                                                      |
| D5   | claude         | all in class | D2 git and public HTTPS; internal home disk. Creates main sparse checkout plus root .ci.bazelrc for installers.                                               |
| E1   | claude         | all in class | D2 Homebrew Tailscale and B4; root daemon/socket.                                                                                                             |
| E2   | browser        | all in class | E1 daemon, B4 and human tailnet login; records hostname/address and operator.                                                                                 |
| E3   | browser        | all in class | E2 or E6 joined node; tailnet administrator browser; laptop Python/SSH from A0/B3.                                                                            |
| E4   | claude         | all in class | E joined tailnet; A0 existing hub/alias; wired LAN and mDNS; curl/nc native on Mac or C13 on Linux.                                                           |
| F3   | laptop         | all in class | A3 external disk plan and B3; laptop TTY sudo; configures automount before external paths are used.                                                           |
| F9   | laptop         | all in class | M4 external disk A3, F3 automount, laptop sudo; verified empty disk or existing ssd; creates/mounts /Volumes/ssd before F2.                                   |
| F4   | laptop         | zakalwe      | A3 disk and F3 automount; M6 build-storage or zakalwe F9 ssd; laptop sudo; empty new output-base directory before F2 markers.                                 |
| F2   | claude         | all in class | F1 or F9 owned /Volumes/ssd and F4 symlink when applicable; user creates caches and markers only after storage is ready.                                      |
| F5   | screen-sharing | all in class | F3/F4/F9 storage and A5 Screen Sharing; monitor prompts during first I/J jobs, not an independent completed pre-grant.                                        |
| G1   | claude         | all in class | D1 CLT/tar, A0 source Xcodes and forwarded laptop SSH agent; writable /Applications and disk headroom from F.                                                 |
| G2   | claude         | all in class | G1 bundles, B4 sudo and C4 GUI/LaunchServices; licenses and registers both versions.                                                                          |
| G3   | claude         | all in class | G2 Xcode and Internet/disk headroom; optional runtime only if pipeline needs it.                                                                              |
| H1   | claude         | all in class | B2 .ssh and D2 git/SSH; generates Mac GitHub key only if missing; records GitHub host key.                                                                    |
| H2   | laptop         | all in class | H1 public key and A0 laptop GitHub key-management scope.                                                                                                      |
| H3   | claude         | all in class | H2 key authorized at GitHub and D2 git; verifies repo access before agent starts.                                                                             |
| H4   | screen-sharing | all in class | D2 gh and C4 GUI/login keychain; human OAuth login stores credential for GUI agent jobs.                                                                      |
| I1   | laptop         | all in class | A0 Buildkite token UI and B3 SSH; securely stages token on Mac.                                                                                               |
| I2   | claude         | all in class | D2 Buildkite, I1 token (or existing config on rerun), H3/H4, F storage; creates configs/directories with class-specific spawn counts.                         |
| I3   | claude         | all in class | I2 hook directory; E4 Tailscale hub route. Watchdog flag can be written before K4, but no job starts until K4/K5.                                             |
| I4   | claude         | all in class | I2 configs and D1 directories; stages validated plists outside LaunchAgents to prevent early login startup.                                                   |
| J1   | laptop         | all in class | A0 laptop Buildkite artifacts/SSH; D5 bundle unpacker/Python; checksum and signed bundle staged internally.                                                   |
| J2   | claude         | all in class | J1 bundle, D5 verifying installer, B4 and Apple certificate Internet; installs signature chain and binary while unloaded.                                     |
| J3   | claude         | all in class | J2 binary/directories, D5 templates, F writable store, J slot budget; writes plist/config/bootstrap inventory using parsed values.                            |
| J4   | claude         | all in class | J3 wrapper/strict marker and G1/G2 Xcodes; verifies SDK paths before actions.                                                                                 |
| J5   | screen-sharing | all in class | J2 signed identity, J3 config, G2 developer setup and A5/C4 GUI; fresh-host network prompt completed jointly with J6.                                         |
| J6   | claude         | all in class | J3/J4, J5 human watching GUI, E4 LAN hub, F storage; only starts when pipelines are idle.                                                                     |
| J7   | laptop         | all in class | J6 registration and A0 laptop main checkout/Bazel; pins worker routing and inspects worker logs.                                                              |
| K1   | claude         | all in class | D2 Beszel, C4 GUI, E tailnet IP, F disks, A0 reachable Mac source, D1 LaunchAgents directory; set listen/disks before load.                                   |
| K2   | browser        | all in class | K1 listening agent; human Beszel hub browser access via tailnet.                                                                                              |
| K3   | claude         | all in class | D5 checkout, D2 brew, E IP, C4 GUI; installer supplies exporter binary/job before monitoring registration.                                                    |
| K4   | claude         | all in class | D5 installer/Python, B4 root watchdog permission, E IP, I3 hook path; installs watchdog and verifies before I5.                                               |
| K5   | claude         | all in class | J3 worker plist/store, I4 prepared agent paths, I2 hooks, D5 root .ci.bazelrc, F disks and E IP; installs probe/hooks before I5.                              |
| J8   | laptop         | all in class | J7 worker gate and K3–K5 exporters; laptop repo, bootstrap record, deploy public key, verified host key and secret UI. Prepares combined PR; K6 publishes it. |
| K6   | laptop         | all in class | J8 inventory draft and K3–K5 live exporters; laptop Python/Bazel and repo; publish combined PR, wait for monitoring deployment.                               |
| J9   | laptop         | all in class | K6 merged inventory/monitoring; laptop existing hub-owner SSH/user systemd; set total count, restart exporter only.                                           |
| K7   | claude         | all in class | K6 monitoring deployment and J9 expected count; A0 existing hub access to Prometheus/Grafana.                                                                 |
| M1   | laptop         | all in class | A0 laptop protected p12 export, B3 transfer, C4 login keychain; download intermediate but defer import until M2 unlocks keychain.                             |
| M2   | laptop         | all in class | M1 p12/intermediate, human export/login passwords, writable login keychain; unlock before imports and partition-list update.                                  |
| M3   | claude         | all in class | M2 signing identity/authorization, C4 GUI and D1 LaunchAgents directory; one-shot GUI signing proof before macOS production agent starts.                     |
| M4   | laptop         | all in class | M2 identity and human login password; conditional reauthorization after Xcode changes, followed by M3.                                                        |
| I7   | screen-sharing | all in class | A5/C4 Screen Sharing, D2 actual versioned Buildkite binary; only if named by prompt during I5; monitor with F5.                                               |
| I5   | laptop         | all in class | I2–I4, H3/H4, G2, J7, K4/K5 and M3; laptop Buildkite credentials; installs staged test plist, smoke build before I6.                                          |
| I6   | claude         | all in class | I5 passing smoke, M3 signing and idle test agents; activates both queues after prerequisites.                                                                 |
| L1   | claude         | all in class | Agents/workers/monitoring already configured and idle; B4 reboot sudo, C4 Mac auto-login or J10 Linux lingering; laptop validates after restart.              |
| L2   | claude         | all in class | B2/B3 working key login, B4 sudo and sshd; validate effective key-only config and second connection before removing setup sudo.                               |
| L3   | claude         | all in class | L1/L2 completed plus all setup requiring sudo; removes grant, verifies no unattended root access remains.                                                     |
| L4   | laptop         | all in class | E joined tailnet, L1 successful reboot, B1 managed laptop SSH entry; switch to tailnet FQDN and verify key login.                                             |
| N1   | browser        | all in class | Merged main release build, existing inventory/deploy credentials and human Buildkite approval; no local host mutation.                                        |
| N2   | laptop         | all in class | Existing inventory and laptop repo; Linux memory cap updated via human sudo before approved slot increase; gated release applies changes.                     |
| N3   | screen-sharing | all in class | Existing I7 grant and updated versioned binary; human GUI re-grants only if required.                                                                         |
| N4   | laptop         | all in class | New Xcode installed, M2 identity; human M4 authorization, then M3/J4 verification; reopen B4 window for agent maintenance.                                    |
| N5   | claude         | all in class | B3 SSH (L4 tailnet); mounted F disks after restart; reopen B4 window for agent maintenance, then remove it.                                                   |

## beelink-ser

| Step | Who     | Hosts        | Prerequisites                                                                                                                                                               |
| ---- | ------- | ------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A0   | laptop  | all in class | Laptop tools, SSH key and agent; GitHub/Buildkite credentials; reachable existing hub and copy source. No new-host access yet.                                              |
| A8   | at-mac  | all in class | Physical firmware access; no OS/SSH dependency. Applies to both Linux classes.                                                                                              |
| A9   | at-mac  | all in class | Beelink firmware only; UMA reservation must precede RAM-based slot/resource sizing. Excluded from nuc11.                                                                    |
| A10  | at-mac  | all in class | Console, installer and Internet; creates bduff with sudo, host name and OpenSSH.                                                                                            |
| A12  | at-mac  | all in class | A10 console sudo and apt/Internet; installs Avahi/NSS, starts mDNS; laptop on same LAN verifies name.                                                                       |
| C12  | at-mac  | all in class | A10/A12 console and netplan; known wired interface/MAC. Adds the wired port (optional: true) beside the installer entry; netplan try or scheduled apply.                    |
| A11  | at-mac  | all in class | Physical disk identification; no mount yet. F6 prepares it.                                                                                                                 |
| A13  | at-mac  | all in class | C12 wired route; A12 laptop resolution repeated after Wi-Fi/adapter removal. Must precede SSH hand-off and I/J.                                                             |
| C20  | at-mac  | all in class | C12/A13 wired default route verified; removes installer Wi-Fi netplan entry and downs wireless links.                                                                       |
| A14  | at-mac  | all in class | A12 Internet at console; installs/joins Tailscale so a remote laptop can reach the host by MagicDNS name before B6. Optional on the LAN.                                    |
| B6   | laptop  | all in class | A0 laptop key/tools; A10/A12/C12/A13 on Linux, A14 for a remote laptop; managed SSH entry with literal bduff (B6) and a LAN or MagicDNS name.                               |
| B2   | laptop  | all in class | B6 reachable SSH; laptop public key and host account password; creates authorized_keys.                                                                                     |
| B3   | laptop  | all in class | B2 authorized key and SSH config; verifies passwordless login as correct user.                                                                                              |
| B4   | laptop  | all in class | B3 login plus account sudo password via laptop TTY; creates temporary ci-bootstrap grant, verifies sudo -n.                                                                 |
| A7   | claude  | all in class | A10 installed OS and B3/B4 hand-off; sysfs firmware files. Moved out of pre-SSH section A.                                                                                  |
| C11  | claude  | all in class | A10 OS, A8/A9 firmware decisions, B3/B4, C12 wired address; reads memory and disk inventory.                                                                                |
| C21  | claude  | all in class | B4 and sshd; stops forwarded LC\_\* acceptance; after B6, before C13 and other noisy steps.                                                                                 |
| C13  | claude  | all in class | B3/B4 and apt Internet; installs development tools, Python, curl, bubblewrap, UFW and Avahi (idempotent repeat of A12).                                                     |
| C14  | claude  | all in class | B4 and C13 locale tools; hostname already established by A10/A12 so this cannot be the first naming step.                                                                   |
| C15  | claude  | all in class | B4, systemd and installed OS; prevents sleep.                                                                                                                               |
| C16  | claude  | all in class | B4 and apt; needrestart configuration only when that package exists; no agent service required to write policy.                                                             |
| C17  | claude  | all in class | A12/C13 Avahi and Python; B4 sudo; updates correct Avahi sections then restarts and prints values.                                                                          |
| C18  | claude  | all in class | C13 UFW and B4; allows SSH/mDNS before enabling firewall. tailscale0 rule may precede interface creation.                                                                   |
| C19  | claude  | all in class | A10 storage, B4, swap tools; sets vm.swappiness=10 in sysctl.d; preserves installer swap and activates only a verified swap file.                                           |
| I8   | claude  | all in class | C13 curl, GnuPG, apt and B4; masks system service before package install; creates buildkite-agent/home before D6, F and H.                                                  |
| D6   | claude  | all in class | I8 agent account and B4 sysctl; tests namespaces as both bduff and buildkite-agent, never root.                                                                             |
| D7   | claude  | all in class | C13 package/network tools and B4; writes gh, NodeSource node_26.x and Azure CLI (resolute) apt sources explicitly; installs Bazelisk, gh, Node, az.                         |
| D8   | claude  | all in class | C13 apt/B4 and A0 reachable peers; ensures both awk paths and diffs every \_RUNTIME_TOOLS path before any build snapshot.                                                   |
| D9   | claude  | all in class | C13 git/apt and B4; creates bduff and agent-owned public main checkouts, installs disk tools and later diagnostic tools.                                                    |
| E5   | claude  | all in class | C13 curl and B4; installs Linux Tailscale daemon via Internet.                                                                                                              |
| E6   | browser | all in class | E5 daemon, B4 and human tailnet login; registers bduff operator.                                                                                                            |
| E3   | browser | all in class | E2 or E6 joined node; tailnet administrator browser; laptop Python/SSH from A0/B3.                                                                                          |
| E7   | claude  | all in class | E joined tailnet; A0 existing hub/alias; wired LAN and mDNS; getent/curl/nc from C13 (E7).                                                                                  |
| F6   | claude  | all in class | A11 disk plan, D9 parted/LVM, C13 disk tools, I8 agent user, B4; creates/mounts verified ext4 then grants agent ownership.                                                  |
| F7   | claude  | all in class | F6 mounted disk, A10 bduff and B4; choose writable worker data path with headroom for store plus executable copies.                                                         |
| F8   | claude  | all in class | F6 mount, I8 agent home and masked service, C13 Python; migrate while idle before any builds create/use cache.                                                              |
| H5   | claude  | all in class | I8 buildkite-agent/home, C13 SSH/git and B4; generates agent key as that account.                                                                                           |
| H6   | laptop  | all in class | H5 public key; B4 for remote read; A0 laptop gh authorization.                                                                                                              |
| H7   | claude  | all in class | H6 GitHub account key, C13 git and B4 to switch to agent user.                                                                                                              |
| H8   | laptop  | all in class | I8 agent home, D7 gh, B4 and human OAuth; token stored as agent user.                                                                                                       |
| I9   | laptop  | all in class | A0 Buildkite token UI and B3 SSH; securely stages token on Linux.                                                                                                           |
| I10  | laptop  | all in class | I8 agent, I9 token, F6/F8 storage, H7/H8 credentials; writes configs and copies existing reporter map when enabled, using laptop sudo access.                               |
| I11  | claude  | all in class | I8 system service, C11 RAM and worker slot budget, B4; writes resource cap before startup.                                                                                  |
| J10  | claude  | all in class | A10 bduff and B4 loginctl; enables persistent user manager before sandbox/worker units.                                                                                     |
| J11  | laptop  | all in class | A0 laptop release artifact credentials/SSH, D9 bundle unpacker, C13 Python; verified glibc binary installed while stopped.                                                  |
| J13  | claude  | all in class | J11 directory, D9 config renderer/templates, F7 writable path, C11 slot/memory choice; writes config and bootstrap inventory before sandbox verification.                   |
| J12  | claude  | all in class | J10 lingering, J13 sandbox entrypoint config, D9 checkout, C13 Python/bubblewrap, D6 namespaces, C18 LAN status port; sync/status units before worker registration.         |
| J14  | claude  | all in class | J12 user unit directory, D9 templates, C11 RAM and I11 budget; service/cap before worker starts.                                                                            |
| J15  | laptop  | all in class | J12 reporter healthy and J14 unit; laptop sudo on existing agents plus I10 new agent hook; update maps before registering worker.                                           |
| J16  | laptop  | all in class | J15 registration and complete sandbox; laptop SSH and D9 agent-owned main checkout/Bazel with Linux remote platform; per-worker gate before inventory/agent production use. |
| K8   | claude  | all in class | C13 tools, B4, E IP, A0 reachable Linux source (empiricist); EXTRA_FILESYSTEMS only when F6 mounted /mnt/ssd.                                                               |
| K9   | browser | all in class | K8 listener, human Beszel browser and tailnet access.                                                                                                                       |
| K10  | claude  | all in class | D9 checkout, B4 apt and E IP; stop old user exporter first; verify curl retries until the service answers.                                                                  |
| J17  | laptop  | all in class | J16 worker gate and K10 exporter; laptop repo/credentials, bootstrap record, deploy public key, pinned key UI; same inventory operation as J8 for Linux, published by K11.  |
| K11  | laptop  | all in class | J17 inventory draft and K10 live exporter; laptop repo/Python/Bazel, then existing hub-owner SSH; publishes monitoring and sets expected count.                             |
| I12  | laptop  | all in class | I10/I11, H7/H8, F6/F8, J16 sandbox/worker and K10; unmask only now, start system agent and laptop smoke build.                                                              |
| I13  | claude  | all in class | I12 passing smoke and idle agent; switch test queue to production and show config/service state.                                                                            |
| L5   | claude  | all in class | Agents/workers/monitoring already configured and idle; B4 reboot sudo, Linger and units (L5).                                                                               |
| L2   | claude  | all in class | B2/B3 working key login, B4 sudo and sshd; validate effective key-only config and second connection before removing setup sudo.                                             |
| L3   | claude  | all in class | L1/L2 completed plus all setup requiring sudo; removes grant, verifies no unattended root access remains.                                                                   |
| L4   | laptop  | all in class | E joined tailnet, L5 reboot, B6 managed laptop SSH entry; drops HostName (MagicDNS) or sets the tailnet FQDN.                                                               |
| N1   | browser | all in class | Merged main release build, existing inventory/deploy credentials and human Buildkite approval; no local host mutation.                                                      |
| N2   | laptop  | all in class | Existing inventory and laptop repo; Linux memory cap updated via human sudo before approved slot increase; gated release applies changes.                                   |
| N6   | at-mac  | all in class | Physical Linux power/firmware access if unreachable; A8 unattended power setting; no SSH assumed.                                                                           |
| N7   | laptop  | headcrash    | Existing headcrash hub and human privileged access after L3; repository hub-specific procedure and idle/drained pipeline window.                                            |
| O4   | claude  | headcrash    | headcrash SSH, D9 checkout, J10/J12 sandbox prerequisites; reopen B4 window for agent maintenance, close with L3.                                                           |
| O5   | claude  | empiricist   | empiricist SSH, D9 checkout, J10/J12 sandbox prerequisites; reopen B4 window for agent maintenance, close with L3.                                                          |
| O9   | laptop  | empiricist   | empiricist SSH, human sudo, D9 checkout/E IP; stop old user exporter to free port before K10 system install.                                                                |
| O11  | laptop  | headcrash    | headcrash SSH/human sudo, F6 mount, D9 lsof; prove old stores unused before deleting only named orphan paths.                                                               |
| O12  | laptop  | headcrash    | headcrash SSH/human sudo, D9 sysstat, existing hub CAS mount; identify actual device before diagnostics; no automatic tuning.                                               |
| O13  | laptop  | headcrash    | headcrash SSH/human sudo, swap/proc tools; inspect evidence before optional swappiness change; no automatic swap migration.                                                 |
| O8   | laptop  | headcrash    | All headcrash root remediation complete; human SSH/sudo; remove leftover B4 rule and verify bduff, not Mac username.                                                        |

## nuc11

| Step | Who     | Hosts        | Prerequisites                                                                                                                                                               |
| ---- | ------- | ------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A0   | laptop  | all in class | Laptop tools, SSH key and agent; GitHub/Buildkite credentials; reachable existing hub and copy source. No new-host access yet.                                              |
| A8   | at-mac  | all in class | Physical firmware access; no OS/SSH dependency. Applies to both Linux classes.                                                                                              |
| A10  | at-mac  | all in class | Console, installer and Internet; creates bduff with sudo, host name and OpenSSH.                                                                                            |
| A12  | at-mac  | all in class | A10 console sudo and apt/Internet; installs Avahi/NSS, starts mDNS; laptop on same LAN verifies name.                                                                       |
| C12  | at-mac  | all in class | A10/A12 console and netplan; known wired interface/MAC. Adds the wired port (optional: true) beside the installer entry; netplan try or scheduled apply.                    |
| A11  | at-mac  | all in class | Physical disk identification; no mount yet. F6 prepares it.                                                                                                                 |
| A13  | at-mac  | all in class | C12 wired route; A12 laptop resolution repeated after Wi-Fi/adapter removal. Must precede SSH hand-off and I/J.                                                             |
| C20  | at-mac  | all in class | C12/A13 wired default route verified; removes installer Wi-Fi netplan entry and downs wireless links.                                                                       |
| A14  | at-mac  | all in class | A12 Internet at console; installs/joins Tailscale so a remote laptop can reach the host by MagicDNS name before B6. Optional on the LAN.                                    |
| B6   | laptop  | all in class | A0 laptop key/tools; A10/A12/C12/A13 on Linux, A14 for a remote laptop; managed SSH entry with literal bduff (B6) and a LAN or MagicDNS name.                               |
| B2   | laptop  | all in class | B6 reachable SSH; laptop public key and host account password; creates authorized_keys.                                                                                     |
| B3   | laptop  | all in class | B2 authorized key and SSH config; verifies passwordless login as correct user.                                                                                              |
| B4   | laptop  | all in class | B3 login plus account sudo password via laptop TTY; creates temporary ci-bootstrap grant, verifies sudo -n.                                                                 |
| A7   | claude  | all in class | A10 installed OS and B3/B4 hand-off; sysfs firmware files. Moved out of pre-SSH section A.                                                                                  |
| C11  | claude  | all in class | A10 OS, A8/A9 firmware decisions, B3/B4, C12 wired address; reads memory and disk inventory.                                                                                |
| C21  | claude  | all in class | B4 and sshd; stops forwarded LC\_\* acceptance; after B6, before C13 and other noisy steps.                                                                                 |
| C13  | claude  | all in class | B3/B4 and apt Internet; installs development tools, Python, curl, bubblewrap, UFW and Avahi (idempotent repeat of A12).                                                     |
| C14  | claude  | all in class | B4 and C13 locale tools; hostname already established by A10/A12 so this cannot be the first naming step.                                                                   |
| C15  | claude  | all in class | B4, systemd and installed OS; prevents sleep.                                                                                                                               |
| C16  | claude  | all in class | B4 and apt; needrestart configuration only when that package exists; no agent service required to write policy.                                                             |
| C17  | claude  | all in class | A12/C13 Avahi and Python; B4 sudo; updates correct Avahi sections then restarts and prints values.                                                                          |
| C18  | claude  | all in class | C13 UFW and B4; allows SSH/mDNS before enabling firewall. tailscale0 rule may precede interface creation.                                                                   |
| C19  | claude  | all in class | A10 storage, B4, swap tools; sets vm.swappiness=10 in sysctl.d; preserves installer swap and activates only a verified swap file.                                           |
| I8   | claude  | all in class | C13 curl, GnuPG, apt and B4; masks system service before package install; creates buildkite-agent/home before D6, F and H.                                                  |
| D6   | claude  | all in class | I8 agent account and B4 sysctl; tests namespaces as both bduff and buildkite-agent, never root.                                                                             |
| D7   | claude  | all in class | C13 package/network tools and B4; writes gh, NodeSource node_26.x and Azure CLI (resolute) apt sources explicitly; installs Bazelisk, gh, Node, az.                         |
| D8   | claude  | all in class | C13 apt/B4 and A0 reachable peers; ensures both awk paths and diffs every \_RUNTIME_TOOLS path before any build snapshot.                                                   |
| D9   | claude  | all in class | C13 git/apt and B4; creates bduff and agent-owned public main checkouts, installs disk tools and later diagnostic tools.                                                    |
| E5   | claude  | all in class | C13 curl and B4; installs Linux Tailscale daemon via Internet.                                                                                                              |
| E6   | browser | all in class | E5 daemon, B4 and human tailnet login; registers bduff operator.                                                                                                            |
| E3   | browser | all in class | E2 or E6 joined node; tailnet administrator browser; laptop Python/SSH from A0/B3.                                                                                          |
| E7   | claude  | all in class | E joined tailnet; A0 existing hub/alias; wired LAN and mDNS; getent/curl/nc from C13 (E7).                                                                                  |
| F6   | claude  | all in class | A11 disk plan, D9 parted/LVM, C13 disk tools, I8 agent user, B4; creates/mounts verified ext4 then grants agent ownership.                                                  |
| F7   | claude  | all in class | F6 mounted disk, A10 bduff and B4; choose writable worker data path with headroom for store plus executable copies.                                                         |
| F8   | claude  | all in class | F6 mount, I8 agent home and masked service, C13 Python; migrate while idle before any builds create/use cache.                                                              |
| H5   | claude  | all in class | I8 buildkite-agent/home, C13 SSH/git and B4; generates agent key as that account.                                                                                           |
| H6   | laptop  | all in class | H5 public key; B4 for remote read; A0 laptop gh authorization.                                                                                                              |
| H7   | claude  | all in class | H6 GitHub account key, C13 git and B4 to switch to agent user.                                                                                                              |
| H8   | laptop  | all in class | I8 agent home, D7 gh, B4 and human OAuth; token stored as agent user.                                                                                                       |
| I9   | laptop  | all in class | A0 Buildkite token UI and B3 SSH; securely stages token on Linux.                                                                                                           |
| I10  | laptop  | all in class | I8 agent, I9 token, F6/F8 storage, H7/H8 credentials; writes configs and copies existing reporter map when enabled, using laptop sudo access.                               |
| I11  | claude  | all in class | I8 system service, C11 RAM and worker slot budget, B4; writes resource cap before startup.                                                                                  |
| J10  | claude  | all in class | A10 bduff and B4 loginctl; enables persistent user manager before sandbox/worker units.                                                                                     |
| J11  | laptop  | all in class | A0 laptop release artifact credentials/SSH, D9 bundle unpacker, C13 Python; verified glibc binary installed while stopped.                                                  |
| J13  | claude  | all in class | J11 directory, D9 config renderer/templates, F7 writable path, C11 slot/memory choice; writes config and bootstrap inventory before sandbox verification.                   |
| J12  | claude  | all in class | J10 lingering, J13 sandbox entrypoint config, D9 checkout, C13 Python/bubblewrap, D6 namespaces, C18 LAN status port; sync/status units before worker registration.         |
| J14  | claude  | all in class | J12 user unit directory, D9 templates, C11 RAM and I11 budget; service/cap before worker starts.                                                                            |
| J15  | laptop  | all in class | J12 reporter healthy and J14 unit; laptop sudo on existing agents plus I10 new agent hook; update maps before registering worker.                                           |
| J16  | laptop  | all in class | J15 registration and complete sandbox; laptop SSH and D9 agent-owned main checkout/Bazel with Linux remote platform; per-worker gate before inventory/agent production use. |
| K8   | claude  | all in class | C13 tools, B4, E IP, A0 reachable Linux source (empiricist); EXTRA_FILESYSTEMS only when F6 mounted /mnt/ssd.                                                               |
| K9   | browser | all in class | K8 listener, human Beszel browser and tailnet access.                                                                                                                       |
| K10  | claude  | all in class | D9 checkout, B4 apt and E IP; stop old user exporter first; verify curl retries until the service answers.                                                                  |
| J17  | laptop  | all in class | J16 worker gate and K10 exporter; laptop repo/credentials, bootstrap record, deploy public key, pinned key UI; same inventory operation as J8 for Linux, published by K11.  |
| K11  | laptop  | all in class | J17 inventory draft and K10 live exporter; laptop repo/Python/Bazel, then existing hub-owner SSH; publishes monitoring and sets expected count.                             |
| I12  | laptop  | all in class | I10/I11, H7/H8, F6/F8, J16 sandbox/worker and K10; unmask only now, start system agent and laptop smoke build.                                                              |
| I13  | claude  | all in class | I12 passing smoke and idle agent; switch test queue to production and show config/service state.                                                                            |
| L5   | claude  | all in class | Agents/workers/monitoring already configured and idle; B4 reboot sudo, Linger and units (L5).                                                                               |
| L2   | claude  | all in class | B2/B3 working key login, B4 sudo and sshd; validate effective key-only config and second connection before removing setup sudo.                                             |
| L3   | claude  | all in class | L1/L2 completed plus all setup requiring sudo; removes grant, verifies no unattended root access remains.                                                                   |
| L4   | laptop  | all in class | E joined tailnet, L5 reboot, B6 managed laptop SSH entry; drops HostName (MagicDNS) or sets the tailnet FQDN.                                                               |
| N1   | browser | all in class | Merged main release build, existing inventory/deploy credentials and human Buildkite approval; no local host mutation.                                                      |
| N2   | laptop  | all in class | Existing inventory and laptop repo; Linux memory cap updated via human sudo before approved slot increase; gated release applies changes.                                   |
| N6   | at-mac  | all in class | Physical Linux power/firmware access if unreachable; A8 unattended power setting; no SSH assumed.                                                                           |
| O3   | at-mac  | diziet       | Physical access to offline diziet; power restores SSH/tailnet/user services before O7 can run.                                                                              |
| O6   | claude  | zoologist    | zoologist SSH, D9 checkout, J10/J12 sandbox prerequisites; reopen B4 window for agent maintenance, close with L3.                                                           |
| O7   | claude  | diziet       | O3 restores diziet, D9 checkout, J10/J12 sandbox prerequisites; reopen B4 window for agent maintenance, close with L3.                                                      |
| O10  | laptop  | zoologist    | zoologist SSH, human sudo, D9 checkout/E IP; stop old user exporter to free port before K10 system install.                                                                 |
