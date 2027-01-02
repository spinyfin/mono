//! `bossctl devices` — set up the engine's Tailscale listener and manage the
//! devices paired with it.
//!
//! The listener setting goes through `SetSetting` on the operator API,
//! falling back to the frontend socket when `client_operator_api` is off.
//! Pairing, listing and revocation use `SessionService` on the engine's local
//! `*.grpc.sock` through [`crate::api_client`]; the engine owns every piece of
//! pairing state.

use std::io::IsTerminal as _;

use anyhow::{Context, Result, bail};
use boss_client::RpcCallError;
use boss_protocol::{FrontendEvent, rpc};
use boss_protocol_client::v1::session_service_client::SessionServiceClient;
use boss_protocol_client::v1::{
    CreatePairingInviteRequest, ListPairedDevicesRequest, PairedDevice, RevokePairedDeviceRequest,
};
use clap::Subcommand;
use qrcode::render::unicode::Dense1x2;
use qrcode::{EcLevel, QrCode};
use serde_json::json;

use crate::api_client::{ApiClient, PermissionHint, request, take_operator_outcome};
use boss_protocol_client_convert::setting_set_from_proto;
use boss_protocol_client_operator::v1 as proto;
use tonic::Code;

const LISTEN_SETTING: &str = "client_api.listen";
const SET_SETTING_PATH: &str = "/boss.client.v1.SettingsService/SetSetting";
const DEFAULT_PORT: u16 = 9443;
const CREATE_PAIRING_INVITE_PATH: &str = "/boss.client.v1.SessionService/CreatePairingInvite";
const LIST_PAIRED_DEVICES_PATH: &str = "/boss.client.v1.SessionService/ListPairedDevices";
const REVOKE_PAIRED_DEVICE_PATH: &str = "/boss.client.v1.SessionService/RevokePairedDevice";
const RESTART_HINT: &str = "The engine reads this at startup. Restart it with `boss engine stop` \
                            (Boss.app starts a new one; without the app, run `boss engine start`).";

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum DevicesAction {
    /// Listen for paired devices on this machine's Tailscale address.
    ///
    /// Saves `client_api.listen = "tailscale:<port>"` to the engine's
    /// settings. Takes effect when the engine next starts.
    EnableListener {
        #[arg(long, default_value_t = DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    /// Stop listening for remote devices from the next engine start.
    ///
    /// To cut remote access immediately, also run
    /// `bossctl flags set client_network_api off`.
    DisableListener,
    /// Print a single-use pairing QR code and `boss-pair://v1` URI.
    ///
    /// The URI contains a secret: anyone on your tailnet who sees it before
    /// it is used or expires can pair a device.
    Pair {
        /// Label for the invite, e.g. `phone`.
        #[arg(long)]
        name: String,
    },
    /// List paired devices, their client versions and revocation state.
    List,
    /// Revoke a device; its open streams end immediately.
    Revoke {
        /// Device id from `bossctl devices list`.
        device_id: String,
    },
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, action: DevicesAction) -> Result<()> {
    let output = match action {
        DevicesAction::EnableListener { port } => set_listener(socket_path, json, format!("tailscale:{port}")).await?,
        DevicesAction::DisableListener => set_listener(socket_path, json, String::new()).await?,
        action => {
            let api = ApiClient::connect(socket_path, PermissionHint::OperatorOnly).await?;
            match action {
                DevicesAction::Pair { name } => pair(&api, &name, json, std::io::stdout().is_terminal()).await?,
                DevicesAction::List => list(&api, json).await?,
                DevicesAction::Revoke { device_id } => revoke(&api, &device_id, json).await?,
                DevicesAction::EnableListener { .. } | DevicesAction::DisableListener => unreachable!(),
            }
        }
    };
    println!("{output}");
    Ok(())
}

fn listener_status_error(api: &ApiClient, status: tonic::Status) -> anyhow::Error {
    match status.code() {
        Code::PermissionDenied => anyhow::anyhow!("setting change refused: {}", status.message()),
        Code::FailedPrecondition => anyhow::anyhow!("saving {LISTEN_SETTING} failed: {}", status.message()),
        _ => api.explain_call_status(SET_SETTING_PATH, status),
    }
}

async fn set_listener(socket_path: &Option<String>, json: bool, value: String) -> Result<String> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = api.settings_client();
    let body = proto::SetSettingRequest {
        key: LISTEN_SETTING.to_owned(),
        enabled: None,
        value: Some(value.clone()),
        int_value: None,
    };
    let saved = match take_operator_outcome(
        SET_SETTING_PATH,
        api.call_outcome_with_status(SET_SETTING_PATH, || {
            let mut client = client.clone();
            let body = body.clone();
            async move { client.set_setting(request(body)).await.map(|reply| reply.into_inner()) }
        })
        .await,
        |status| listener_status_error(&api, status),
    )? {
        Some(response) => setting_set_from_proto(response)
            .map_err(|error| anyhow::anyhow!("saving {LISTEN_SETTING} failed: {error}"))?
            .value
            .unwrap_or_default(),
        None => {
            let mut client = super::connect(socket_path).await?;
            match client
                .call(rpc::SetSetting {
                    key: LISTEN_SETTING.to_owned(),
                    enabled: None,
                    value: Some(value),
                    int_value: None,
                })
                .await
            {
                Ok(reply) => reply.value.unwrap_or_default(),
                Err(RpcCallError::Transport(error)) => {
                    return Err(error).context("saving the listener setting");
                }
                Err(RpcCallError::Reply(event)) => match *event {
                    FrontendEvent::WorkerTierDenied { denial } => {
                        bail!("setting change refused: {}", denial.message)
                    }
                    FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
                        bail!("saving {LISTEN_SETTING} failed: {message}")
                    }
                    other => bail!("engine returned unexpected response: {other:?}"),
                },
            }
        }
    };
    if json {
        return Ok(json!({ "key": LISTEN_SETTING, "value": saved, "restart_required": true }).to_string());
    }
    Ok(format!("Saved {LISTEN_SETTING} = {saved:?}.\n{RESTART_HINT}"))
}

async fn pair(api: &ApiClient, name: &str, json: bool, color: bool) -> Result<String> {
    let client = SessionServiceClient::new(api.channel());
    let invite = api
        .call(CREATE_PAIRING_INVITE_PATH, || {
            let mut client = client.clone();
            let body = CreatePairingInviteRequest { name: name.to_owned() };
            async move { client.create_pairing_invite(request(body)).await }
        })
        .await?
        .into_inner();
    if json {
        return Ok(json!({
            "pairing_uri": invite.pairing_uri,
            "expires_at_ms": invite.expires_at_ms,
        })
        .to_string());
    }
    Ok(format!(
        "{}\n\n{}\n\nScan the code or paste the URI into the Boss app. It works once and expires at {}. \
         Treat it as a password.",
        render_qr(&invite.pairing_uri, color)?,
        invite.pairing_uri,
        format_ms(invite.expires_at_ms),
    ))
}

async fn list(api: &ApiClient, json: bool) -> Result<String> {
    let client = SessionServiceClient::new(api.channel());
    let devices = api
        .call(LIST_PAIRED_DEVICES_PATH, || {
            let mut client = client.clone();
            async move { client.list_paired_devices(request(ListPairedDevicesRequest {})).await }
        })
        .await?
        .into_inner()
        .devices;
    Ok(render_devices(&devices, json))
}

async fn revoke(api: &ApiClient, device_id: &str, json: bool) -> Result<String> {
    let client = SessionServiceClient::new(api.channel());
    api.call(REVOKE_PAIRED_DEVICE_PATH, || {
        let mut client = client.clone();
        let body = RevokePairedDeviceRequest {
            device_id: device_id.to_owned(),
        };
        async move { client.revoke_paired_device(request(body)).await }
    })
    .await?;
    if json {
        return Ok(json!({ "device_id": device_id, "revoked": true }).to_string());
    }
    Ok(format!("Revoked {device_id}."))
}

/// A terminal QR code. With `color`, forces black on white so it scans whatever
/// the terminal theme is.
fn render_qr(data: &str, color: bool) -> Result<String> {
    // Lowest error correction: the URI carries a CA certificate, and a screen
    // is scanned undamaged, so keep the code as narrow as possible.
    let code = QrCode::with_error_correction_level(data, EcLevel::L).context("encoding the pairing QR code")?;
    let text = code.render::<Dense1x2>().build();
    if !color {
        return Ok(text);
    }
    Ok(text
        .lines()
        .map(|line| format!("\x1b[38;5;16;48;5;231m{line}\x1b[0m"))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn format_ms(epoch_ms: u64) -> String {
    boss_engine_utils::format_local::format_local_epoch(i64::try_from(epoch_ms / 1000).unwrap_or_default())
}

fn render_devices(devices: &[PairedDevice], json: bool) -> String {
    if json {
        let rows: Vec<_> = devices
            .iter()
            .map(|device| {
                json!({
                    "device_id": device.device_id,
                    "name": device.name,
                    "client_platform": device.client_platform,
                    "last_client_version": device.last_client_version,
                    "paired_at_ms": device.paired_at_ms,
                    "last_seen_at_ms": device.last_seen_at_ms,
                    "revoked_at_ms": device.revoked_at_ms,
                })
            })
            .collect();
        return json!({ "devices": rows }).to_string();
    }
    if devices.is_empty() {
        return "no paired devices".to_owned();
    }
    devices
        .iter()
        .map(|device| {
            let version = if device.last_client_version.is_empty() {
                "unknown"
            } else {
                &device.last_client_version
            };
            let state = match device.revoked_at_ms {
                Some(at) => format!("revoked {}", format_ms(at)),
                None => "active".to_owned(),
            };
            format!(
                "{}  {}  ({} {version})  {state}\n    paired {}, last seen {}",
                device.device_id,
                device.name.escape_debug(),
                device.client_platform.escape_debug(),
                format_ms(device.paired_at_ms),
                device.last_seen_at_ms.map_or_else(|| "never".to_owned(), format_ms),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
#[path = "devices_tests.rs"]
mod tests;
