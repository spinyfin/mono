//! Generated inventory and engine-owned TLS files, re-read on demand. No watcher
//! or cached channel can keep using a replaced identity while the client is idle.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use capture_protocol::MAX_MESSAGE_BYTES;
use capture_protocol::v1::capture_service_client::CaptureServiceClient;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};

#[derive(Clone)]
pub(crate) struct TlsMaterial {
    ca: Certificate,
    identity: Identity,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub name: String,
    pub endpoint: String,
    pub server_name: String,
    pub repositories: Vec<String>,
}

/// Deployment generates this document from the fleet inventory. Authorization
/// here is an eligibility filter; the service independently authorizes requests.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub version: u32,
    pub hosts: Vec<Host>,
}

#[derive(Clone)]
pub struct ConfigFiles {
    pub inventory: PathBuf,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub ca: PathBuf,
}

async fn read(path: &std::path::Path) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() <= 1024 * 1024, "capture configuration exceeds 1 MiB");
    Ok(bytes)
}

impl ConfigFiles {
    pub async fn inventory(&self) -> Result<Inventory> {
        let inventory: Inventory =
            serde_json::from_slice(&read(&self.inventory).await?).context("invalid capture endpoint inventory")?;
        ensure!(
            inventory.version == 1 && inventory.hosts.len() <= 128,
            "unsupported capture inventory"
        );
        let mut names = BTreeSet::new();
        let mut endpoints = BTreeSet::new();
        for host in &inventory.hosts {
            ensure!(
                !host.name.is_empty() && host.name.len() <= 256 && names.insert(&host.name),
                "duplicate, empty or oversized capture host name"
            );
            ensure!(
                host.endpoint.len() <= 2048 && host.server_name.len() <= 253,
                "capture endpoint exceeds size limit"
            );
            ensure!(
                host.endpoint.starts_with("https://") && endpoints.insert(&host.endpoint),
                "capture endpoints must be unique HTTPS URLs"
            );
            ensure!(!host.server_name.is_empty(), "capture TLS server name is required");
        }
        Ok(inventory)
    }

    pub(crate) async fn load_tls(&self) -> Result<TlsMaterial> {
        let ca = read(&self.ca).await.context("capture CA")?;
        let certificate = read(&self.certificate).await.context("capture client certificate")?;
        let private_key = read(&self.private_key).await.context("capture client private key")?;
        pem(&ca, "CA")?;
        pem(&certificate, "client certificate")?;
        pem(&private_key, "client private key")?;
        Ok(TlsMaterial {
            ca: Certificate::from_pem(ca),
            identity: Identity::from_pem(certificate, private_key),
        })
    }

    pub(crate) async fn connect(&self, host: &Host, deadline: Instant) -> Result<CaptureServiceClient<Channel>> {
        let tls = self.load_tls().await?;
        self.connect_with(&tls, host, deadline).await
    }

    pub(crate) async fn connect_with(
        &self,
        tls: &TlsMaterial,
        host: &Host,
        deadline: Instant,
    ) -> Result<CaptureServiceClient<Channel>> {
        crate::bounded(deadline, async {
            let _ = rustls::crypto::ring::default_provider().install_default();
            let config = ClientTlsConfig::new()
                .ca_certificate(tls.ca.clone())
                .identity(tls.identity.clone())
                .domain_name(&host.server_name);
            let channel = Endpoint::from_shared(host.endpoint.clone())?
                .tls_config(config)?
                .connect_timeout(crate::RPC_TIMEOUT)
                .http2_keep_alive_interval(Duration::from_secs(30))
                .keep_alive_timeout(Duration::from_secs(10))
                .keep_alive_while_idle(true)
                .connect()
                .await?;
            Ok(CaptureServiceClient::new(channel)
                .max_decoding_message_size(MAX_MESSAGE_BYTES)
                .max_encoding_message_size(MAX_MESSAGE_BYTES))
        })
        .await
    }
}

fn pem(bytes: &[u8], kind: &str) -> Result<()> {
    let text = std::str::from_utf8(bytes).with_context(|| format!("capture {kind} is not UTF-8"))?;
    ensure!(
        text.contains("BEGIN ") && text.contains("END "),
        "capture {kind} is not a PEM document"
    );
    Ok(())
}
