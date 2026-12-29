# Connect a phone to the laptop engine over Tailscale

How to turn on the engine's client API listener on your laptop, install the Boss iOS app on a physical iPhone, pair the phone with the engine, and revoke the device again.

Run every `bossctl devices` command from your own terminal on the laptop that runs the engine. Boss worker and coordinator sessions are refused.

## Before you start

- Tailscale is installed, running and signed in to the same tailnet on the laptop and on the iPhone. `tailscale ip -4` on the laptop prints an address in `100.64.0.0/10`.
- Boss is running on the laptop.
- An Apple Developer team, an **Apple Development** signing identity in this Mac's keychain, and a development provisioning profile for bundle id `dev.spinyfin.bossios` that includes the iPhone. CI does not sign or install the iOS app.

The listener accepts Tailscale addresses only (`100.64.0.0/10` and `fd7a:115c:a1e0::/48`) and always uses TLS. It is off until you turn it on.

## Turn on the listener

```sh
bossctl devices enable-listener --port 9443
```

This saves `client_api.listen = "tailscale:9443"` to `settings.toml` in the engine's state directory, so the engine started by Boss.app picks it up without any shell environment. The engine reads the setting at startup, so restart it:

```sh
boss engine stop
```

Boss.app starts a new engine by itself. Without the app, run `boss engine start`.

If `BOSS_CLIENT_LISTEN` is set in the engine's environment, it overrides the saved setting.

## Install the app on a physical iPhone

Do this once per iPhone, and again when you want a new build. The profile, identity and team stay on this Mac; they are never passed to CI.

### 1. Register the App ID and device

In [developer.apple.com](https://developer.apple.com) → Certificates, Identifiers & Profiles:

1. Create an iOS App ID for bundle id `dev.spinyfin.bossios` if one does not already exist. No extra capabilities are required.
2. Register the iPhone (Window → Devices in Xcode, or paste the UDID).
3. Create an **iOS App Development** provisioning profile that names that App ID, the Apple Development certificate on this Mac, and the iPhone. Download the `.mobileprovision` to a path outside the repository (for example `~/Library/MobileDevice/Provisioning Profiles/`).

Confirm the identity:

```sh
security find-identity -v -p codesigning
```

Use the quoted `Apple Development: … (TEAMID)` line. The ten characters in the parentheses are the team id.

### 2. Plug in the iPhone and trust this Mac

Unlock the iPhone, connect it over USB (Wi-Fi pairing also works after the first USB pair), and accept the trust prompt on both sides. Xcode → Window → Devices and Simulators should list it as connected.

### 3. Enable Developer Mode

On the iPhone, open Settings → Privacy & Security → Developer Mode and turn it on. Restart when prompted, then unlock the iPhone and confirm **Turn On** after the restart. If the setting is not visible yet, connect the phone to Xcode → Devices and Simulators first.

Developer Mode is separate from trusting this Mac and trusting the developer certificate.

### 4. Build, sign, and install

From a checkout of this repository:

```sh
tools/boss/app-ios/scripts/install-on-iphone.sh \
  --team TEAMID \
  --identity "Apple Development: Name (TEAMID)" \
  --profile "$HOME/Library/MobileDevice/Provisioning Profiles/BossIOS.mobileprovision"
```

The script builds `//tools/boss/app-ios:BossIOS` for `arm64` with `--features=disable_legacy_signing` and `--remote_download_outputs=toplevel`, embeds the profile, signs with that identity, checks `codesign -dv` is Apple Development for that team (not ad-hoc), and runs `xcrun devicectl device install app`.

If more than one device is connected, pass `--device <UDID-or-name>`. To sign without installing, pass `--skip-install`; the signed app is copied into a unique `boss-ios-signed.*` temporary directory, and the script prints its path.

If the repo owner explicitly asked for this install, add `--requested` so its remote build goes ahead of other queued work ([Remote execution priority](../../../../.buildkite/README.md#remote-execution-priority)). Do not use it otherwise.

The same values can be set as `BOSS_IOS_DEVELOPMENT_TEAM`, `BOSS_IOS_CODESIGN_IDENTITY`, `BOSS_IOS_PROVISIONING_PROFILE`, and `BOSS_IOS_DEVICE`.

The first launch on a new iPhone may sit on a "Untrusted Developer" screen until you enable the developer app in Settings → General → VPN & Device Management.

## Pair the iPhone

On the laptop:

```sh
bossctl devices pair --name "my phone"
```

This prints a QR code and the same `boss-pair://v1` URI as text. On the iPhone, open Boss and either scan the code or copy the URI on the Mac and tap **Paste pairing link** (Universal Clipboard). The invite works once and expires after 10 minutes.

The URI contains the secret that pairs a device, so treat it as a password: do not paste it into chat, tickets or logs. The URI also carries the engine's certificate authority, which makes the QR code large (about 110 columns). Widen the terminal or reduce the font size if it wraps.

After a successful pair the app stores the endpoint, pinned CA, device id and bearer token in the iPhone Keychain (`AfterFirstUnlockThisDeviceOnly`) and shows a live connection banner from `WatchEngineStatus`.

## Check and revoke devices

```sh
bossctl devices list
bossctl devices revoke <device-id>
```

`list` shows each device's platform, the client version it last connected with, when it paired, when it was last seen, and whether it is revoked. `revoke` takes effect immediately, including on connections that are already open. The iPhone drops to the pairing screen and must be paired again with a new invite.

Unpairing from the iOS session sheet only forgets the Keychain item on that phone. Revoke on the engine as well if the device should lose access.

All `devices` commands accept the global `--json` flag.

## Turn remote access off

To cut all remote connections immediately, without a restart:

```sh
bossctl flags set client_network_api off
```

Local use of Boss is unaffected. `bossctl flags set client_network_api on` restores remote access.

To stop listening altogether, remove the setting and restart the engine:

```sh
bossctl devices disable-listener
boss engine stop
```

## End-to-end verification checklist (physical iPhone over Tailscale)

Run this checklist after installing a new build on a physical iPhone to confirm the full Tailscale path works outside the simulator and hermetic tests.

- [ ] **Tailnet connectivity**: `tailscale ip -4` returns a `100.64.0.0/10` address on the laptop, and the Tailscale app shows **Connected** on the iPhone on the same tailnet.
- [ ] **Listener active**: `bossctl devices enable-listener --port 9443` has been applied, the engine has been restarted, and `bossctl devices list` succeeds without connection errors.
- [ ] **Pinned-TLS pairing**: `bossctl devices pair --name "<phone>"` prints a QR code and `boss-pair://v1` URI. Scanning or pasting it on the iPhone succeeds, stores credentials in Keychain, and transitions to the tab shell with no TLS warning.
- [ ] **Single-use invite**: Reusing the same pairing URI on a second attempt or device is rejected as invalid or already used.
- [ ] **Live engine status**: The connection banner settles to hidden (healthy engine) and the Session sheet shows the engine name, Tailscale address, engine version, device id, and health.
- [ ] **Coordinator chat**: Sending a prompt from the **Chat** tab streams the reply back over Tailscale. Switching between **Mobile** and **Main** (when remote coordinator instances are enabled) loads each instance's conversation.
- [ ] **In Progress and Ready to Merge**: Both read-only tabs populate from `BoardService.WatchNavigator`, show product switching when multiple products exist, and update when cards change state on the laptop.
- [ ] **Work-item detail sheet**: Tapping a card loads its brief from `GetWorkItem`, displays status/reason/CI/merge readiness, opens the PR link in Safari (when present), and **Ask Coordinator** switches to the **Chat** tab with the composer prefilled.
- [ ] **Background / network transition**: Switching Wi-Fi ↔ cellular (or backgrounding the iPhone for ~30 seconds) reconnects cleanly and resumes status, chat, and board streams from their cursors without losing items.
- [ ] **Kill-switch shutoff and recovery**: Running `bossctl flags set client_network_api off` on the laptop disconnects the phone immediately and blocks new remote requests while local Boss keeps working. Running `bossctl flags set client_network_api on` lets the iPhone reconnect.
- [ ] **Immediate revocation**: Running `bossctl devices revoke <device-id>` on the laptop immediately drops the iPhone back to the pairing screen with the unpaired notice. Re-running `bossctl devices list` shows the device as revoked.

## Certificates

By default the engine creates its own certificate authority and server certificate in `client-api-tls/` inside the state directory, and the pairing URI tells the device to trust that authority only.

To use your own certificate instead, set `BOSS_CLIENT_TLS_CERT` and `BOSS_CLIENT_TLS_KEY` to PEM files in the engine's environment. The certificate must be trusted by the device and name a DNS host that resolves to the laptop's Tailscale address; the pairing URI then uses that name.

## Troubleshooting

| Symptom                                                                       | What to check                                                                                                                       |
| ----------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| `pair` says the listener is not running                                       | Run `enable-listener`, confirm Tailscale is connected, then restart the engine. The engine log says why a listener could not start. |
| `pair` says the client network API is disabled                                | `bossctl flags set client_network_api on`.                                                                                          |
| `engine refused` with a permission message                                    | Run the command from your own terminal, not from a Boss session.                                                                    |
| `cannot reach the engine`                                                     | Start Boss, or `boss engine start`.                                                                                                 |
| The iPhone cannot connect after pairing                                       | Confirm both ends are on the same tailnet and the laptop is awake.                                                                  |
| `install-on-iphone.sh` says the app is still ad-hoc                           | The `--identity` value was not used. Re-run `security find-identity -v -p codesigning` and pass the quoted Apple Development line.  |
| `install-on-iphone.sh` says the profile application-identifier does not match | The profile is for a different bundle id. It must be `TEAMID.dev.spinyfin.bossios`.                                                 |
| `devicectl` cannot find a device                                              | Unlock the iPhone, trust this Mac, and confirm it in Xcode → Devices. Pass `--device` when more than one is connected.              |
| Camera scan does nothing                                                      | Settings → Boss → Camera. You can still paste the pairing link.                                                                     |
| "Developer Mode Required" on the iPhone                                       | Settings → Privacy & Security → Developer Mode → enable, restart, then confirm **Turn On** after unlocking.                         |
| "Untrusted Developer" on the iPhone                                           | Settings → General → VPN & Device Management → enable the developer app.                                                            |
