# Connect a phone to the laptop engine over Tailscale

How to turn on the engine's client API listener on your laptop, pair a device with it, and revoke the device again. This covers the engine side only.

Run every `bossctl devices` command from your own terminal on the laptop that runs the engine. Boss worker and coordinator sessions are refused.

## Before you start

- Tailscale is installed, running and signed in to the same tailnet on the laptop and on the device. `tailscale ip -4` on the laptop prints an address in `100.64.0.0/10`.
- Boss is running.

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

## Pair a device

```sh
bossctl devices pair --name "my phone"
```

This prints a QR code and the same `boss-pair://v1` URI as text. Scan the code or paste the URI into the client. The invite works once and expires after 10 minutes.

The URI contains the secret that pairs a device, so treat it as a password: do not paste it into chat, tickets or logs. The URI also carries the engine's certificate authority, which makes the QR code large (about 110 columns). Widen the terminal or reduce the font size if it wraps.

## Check and revoke devices

```sh
bossctl devices list
bossctl devices revoke <device-id>
```

`list` shows each device's platform, the client version it last connected with, when it paired, when it was last seen, and whether it is revoked. `revoke` takes effect immediately, including on connections that are already open. A revoked device must be paired again with a new invite.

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

## Certificates

By default the engine creates its own certificate authority and server certificate in `client-api-tls/` inside the state directory, and the pairing URI tells the device to trust that authority only.

To use your own certificate instead, set `BOSS_CLIENT_TLS_CERT` and `BOSS_CLIENT_TLS_KEY` to PEM files in the engine's environment. The certificate must be trusted by the device and name a DNS host that resolves to the laptop's Tailscale address; the pairing URI then uses that name.

## Troubleshooting

| Symptom                                        | What to check                                                                                                                       |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| `pair` says the listener is not running        | Run `enable-listener`, confirm Tailscale is connected, then restart the engine. The engine log says why a listener could not start. |
| `pair` says the client network API is disabled | `bossctl flags set client_network_api on`.                                                                                          |
| `engine refused` with a permission message     | Run the command from your own terminal, not from a Boss session.                                                                    |
| `cannot reach the engine`                      | Start Boss, or `boss engine start`.                                                                                                 |
| The device cannot connect after pairing        | Confirm both ends are on the same tailnet and the laptop is awake.                                                                  |
