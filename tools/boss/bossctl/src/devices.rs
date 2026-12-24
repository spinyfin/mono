//! `bossctl devices` — set up the engine's Tailscale listener and manage the
//! devices paired with it.
//!
//! The listener setting goes through `SetSetting` on the frontend socket.
//! Pairing, listing and revocation use `SessionService` on the engine's local
//! `*.grpc.sock`; the engine owns every piece of pairing state.

use std::future::Future;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use boss_client::{BossClient, Discovery};
use boss_protocol::{FrontendEvent, FrontendRequest};
use boss_protocol_client::negotiate::{WIRE_EPOCH, WIRE_EPOCH_METADATA};
use boss_protocol_client::v1::session_service_client::SessionServiceClient;
use boss_protocol_client::v1::{
    CreatePairingInviteRequest, ListPairedDevicesRequest, PairedDevice, RevokePairedDeviceRequest,
};
use clap::Subcommand;
use hyper_util::rt::TokioIo;
use qrcode::render::unicode::Dense1x2;
use qrcode::{EcLevel, QrCode};
use serde_json::json;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

const LISTEN_SETTING: &str = "client_api.listen";
const DEFAULT_PORT: u16 = 9443;
const MAX_ATTEMPTS: u32 = 5;
const INITIAL_BACKOFF: Duration = Duration::from_millis(200);
const MAX_BACKOFF: Duration = Duration::from_secs(2);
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
        DevicesAction::EnableListener { port } => {
            set_listener(
                &mut super::connect(socket_path).await?,
                json,
                format!("tailscale:{port}"),
            )
            .await?
        }
        DevicesAction::DisableListener => {
            set_listener(&mut super::connect(socket_path).await?, json, String::new()).await?
        }
        action => {
            let discovery =
                Discovery::from_env(socket_path.as_deref()).context("resolving engine discovery profile")?;
            let attempts = if super::retries_disabled() { 1 } else { MAX_ATTEMPTS };
            let engine = Engine::new(grpc_socket_path(Path::new(&discovery.socket_path)), attempts);
            match action {
                DevicesAction::Pair { name } => engine.pair(&name, json, std::io::stdout().is_terminal()).await?,
                DevicesAction::List => engine.list(json).await?,
                DevicesAction::Revoke { device_id } => engine.revoke(&device_id, json).await?,
                DevicesAction::EnableListener { .. } | DevicesAction::DisableListener => unreachable!(),
            }
        }
    };
    println!("{output}");
    Ok(())
}

/// The engine serves `<stem>.grpc.sock` beside its `<stem>.sock` frontend socket.
fn grpc_socket_path(frontend_socket: &Path) -> PathBuf {
    frontend_socket.with_extension("grpc.sock")
}

async fn set_listener(client: &mut BossClient, json: bool, value: String) -> Result<String> {
    let response = client
        .send_request(&FrontendRequest::SetSetting {
            key: LISTEN_SETTING.to_owned(),
            enabled: None,
            value: Some(value),
            int_value: None,
        })
        .await
        .context("saving the listener setting")?;
    let saved = match response {
        FrontendEvent::SettingSet { value, .. } => value.unwrap_or_default(),
        FrontendEvent::WorkerTierDenied { denial } => bail!("setting change refused: {}", denial.message),
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("saving {LISTEN_SETTING} failed: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    };
    if json {
        return Ok(json!({ "key": LISTEN_SETTING, "value": saved, "restart_required": true }).to_string());
    }
    Ok(format!("Saved {LISTEN_SETTING} = {saved:?}.\n{RESTART_HINT}"))
}

/// The engine's session service on its local socket.
struct Engine {
    socket: PathBuf,
    attempts: u32,
}

impl Engine {
    fn new(socket: PathBuf, attempts: u32) -> Self {
        Self { socket, attempts }
    }

    fn client(&self) -> SessionServiceClient<Channel> {
        let path = self.socket.clone();
        // Lazy, so a connection failure surfaces as the call's `Unavailable`
        // status and goes through the same retry as any other.
        let channel =
            Endpoint::from_static("http://localhost").connect_with_connector_lazy(tower::service_fn(move |_| {
                let path = path.clone();
                async move { tokio::net::UnixStream::connect(path).await.map(TokioIo::new) }
            }));
        SessionServiceClient::new(channel)
    }

    async fn pair(&self, name: &str, json: bool, color: bool) -> Result<String> {
        // A retry can leave an extra unused invite behind; it expires unseen.
        let client = self.client();
        let invite = retrying(self.attempts, || {
            let mut client = client.clone();
            let body = CreatePairingInviteRequest { name: name.to_owned() };
            async move { client.create_pairing_invite(request(body)).await }
        })
        .await
        .map_err(|status| self.explain(*status))?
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

    async fn list(&self, json: bool) -> Result<String> {
        let client = self.client();
        let devices = retrying(self.attempts, || {
            let mut client = client.clone();
            async move { client.list_paired_devices(request(ListPairedDevicesRequest {})).await }
        })
        .await
        .map_err(|status| self.explain(*status))?
        .into_inner()
        .devices;
        Ok(render_devices(&devices, json))
    }

    async fn revoke(&self, device_id: &str, json: bool) -> Result<String> {
        let client = self.client();
        retrying(self.attempts, || {
            let mut client = client.clone();
            let body = RevokePairedDeviceRequest {
                device_id: device_id.to_owned(),
            };
            async move { client.revoke_paired_device(request(body)).await }
        })
        .await
        .map_err(|status| self.explain(*status))?;
        if json {
            return Ok(json!({ "device_id": device_id, "revoked": true }).to_string());
        }
        Ok(format!("Revoked {device_id}."))
    }

    fn explain(&self, status: Status) -> anyhow::Error {
        let message = status.message();
        match status.code() {
            Code::Unavailable => anyhow!(
                "cannot reach the engine at {}: {message}. Is the engine running?",
                self.socket.display()
            ),
            Code::PermissionDenied => anyhow!(
                "engine refused: {message}. Run this from your own terminal, not from a Boss worker or coordinator session."
            ),
            Code::Unimplemented => anyhow!("the running engine is older than this bossctl; restart it"),
            code => anyhow!("engine refused ({code:?}): {message}"),
        }
    }
}

fn request<T>(body: T) -> Request<T> {
    let mut request = Request::new(body);
    request.metadata_mut().insert(WIRE_EPOCH_METADATA, WIRE_EPOCH.into());
    request
}

/// Run `call` up to `attempts` times, backing off with jitter while it reports
/// a transient status.
async fn retrying<T, F, Fut>(attempts: u32, mut call: F) -> Result<T, Box<Status>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, Status>>,
{
    let mut attempt = 0;
    loop {
        match call().await {
            Err(status)
                if attempt + 1 < attempts && matches!(status.code(), Code::Unavailable | Code::ResourceExhausted) =>
            {
                let delay = boss_backoff::exponential_delay(INITIAL_BACKOFF, MAX_BACKOFF, attempt);
                tokio::time::sleep(boss_backoff::equal_jitter(delay)).await;
                attempt += 1;
            }
            result => return result.map_err(Box::new),
        }
    }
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
