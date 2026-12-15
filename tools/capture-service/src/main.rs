use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use capture_protocol::v1::{HealthRequest, capture_service_client::CaptureServiceClient};
use capture_service::tls::{Security, Trust};
use clap::{Parser, Subcommand};
use serde::Deserialize;
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity};

#[derive(Parser)]
#[command(about = "Independent authenticated fleet capture service")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve authenticated RPCs. SIGHUP atomically reloads trust and policy.
    Serve {
        #[arg(long)]
        listen: SocketAddr,
        #[arg(long)]
        config: PathBuf,
    },
    /// Authenticate to one configured host and print negotiated health.
    Diagnose {
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        server_name: String,
        #[arg(long)]
        ca: PathBuf,
        #[arg(long)]
        cert: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long, default_value_t = capture_protocol::PLAN_VERSION)]
        plan_version: u32,
        #[arg(long)]
        require: Vec<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    hostname: String,
    cert: PathBuf,
    key: PathBuf,
    client_ca: PathBuf,
    allowed_identities: BTreeSet<String>,
}

fn private_key(path: &Path) -> Result<Vec<u8>> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
        bail!("TLS private key must be owner-only: {}", path.display());
    }
    Ok(std::fs::read(path)?)
}

fn load(path: &Path) -> Result<Trust> {
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    for file in [&config.cert, &config.key, &config.client_ca] {
        if !file.is_absolute() {
            bail!("TLS file paths must be absolute");
        }
    }
    Trust::from_pem(
        &std::fs::read(config.cert)?,
        &private_key(&config.key)?,
        &std::fs::read(config.client_ca)?,
        &config.hostname,
        config.allowed_identities,
    )
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    match Cli::parse().command {
        Command::Serve { listen, config } => {
            let security = Security::new(load(&config).context("load capture trust configuration")?);
            let listener = tokio::net::TcpListener::bind(listen).await?;
            let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let reload = security.clone();
            capture_service::serve(listener, security, async move {
                loop {
                    tokio::select! {
                        _ = hup.recv() => match load(&config) {
                            Ok(trust) => { reload.reload(trust); eprintln!("capture trust and policy reloaded"); }
                            Err(error) => eprintln!("capture trust reload rejected; retaining previous configuration: {error:#}"),
                        },
                        _ = term.recv() => break,
                        _ = tokio::signal::ctrl_c() => break,
                    }
                }
            }).await?;
        }
        Command::Diagnose {
            endpoint,
            server_name,
            ca,
            cert,
            key,
            plan_version,
            require,
        } => {
            if !endpoint.starts_with("https://") {
                bail!("capture diagnostics require an https endpoint");
            }
            let tls = ClientTlsConfig::new()
                .domain_name(server_name)
                .ca_certificate(Certificate::from_pem(std::fs::read(ca)?))
                .identity(Identity::from_pem(std::fs::read(cert)?, private_key(&key)?));
            let channel = Endpoint::from_shared(endpoint)?
                .tls_config(tls)?
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(10))
                .connect()
                .await?;
            let health = CaptureServiceClient::new(channel)
                .health(HealthRequest {
                    plan_versions: vec![plan_version],
                    required_capabilities: require,
                })
                .await?
                .into_inner();
            println!("{health:#?}");
            if !health.compatible {
                bail!("host does not support the requested contract");
            }
            if !health.ready {
                bail!("capture unavailable: {}", health.unavailable_reason);
            }
        }
    }
    Ok(())
}
