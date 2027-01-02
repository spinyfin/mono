use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use capture_protocol::v1::{HealthRequest, capture_service_client::CaptureServiceClient};
use capture_runner::driver::WindowHelper;
use capture_runner::job::Tools;
use capture_service::jobs::{self, Jobs, Limits, ProcessExecutor};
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
    /// Without this block the service answers health but accepts no jobs.
    /// Changes take effect on restart, not on reload.
    runner: Option<RunnerConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunnerConfig {
    /// Holds the spool and the service-owned Cube pool.
    service_root: PathBuf,
    /// The installed `capture-runner`.
    runner: PathBuf,
    cube: PathBuf,
    bazel: PathBuf,
    jj: PathBuf,
    /// A node-exporter textfile directory.
    metrics_dir: Option<PathBuf>,
    /// Repositories this host accepts capture jobs for.
    #[serde(default)]
    allowed_repositories: Option<BTreeSet<String>>,
    /// Fixed single slot validation; must be 1 when present.
    #[serde(default)]
    slots_per_host: Option<u32>,
    /// Artifact retention in seconds.
    #[serde(default)]
    retention_seconds: Option<u64>,
    /// Installed signed window-capture helper path.
    #[serde(default)]
    capture_helper: Option<PathBuf>,
    /// Apple Developer ID team ID that must have signed `capture_helper`.
    #[serde(default)]
    capture_team_id: Option<String>,
}

fn parse(path: &Path) -> Result<Config> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

fn open_jobs(config: RunnerConfig) -> Result<Jobs> {
    let paths = [
        &config.service_root,
        &config.runner,
        &config.cube,
        &config.bazel,
        &config.jj,
    ];
    if paths
        .into_iter()
        .chain(&config.metrics_dir)
        .chain(&config.capture_helper)
        .any(|p| !p.is_absolute())
    {
        bail!("runner paths must be absolute");
    }
    if let Some(slots) = config.slots_per_host
        && slots != 1
    {
        bail!("slots_per_host must be 1 (got {slots})");
    }
    if let Some(allowed) = &config.allowed_repositories
        && allowed.is_empty()
    {
        bail!("allowed_repositories must not be empty when set");
    }
    let window = match (config.capture_helper, config.capture_team_id) {
        (Some(path), Some(team_id)) => {
            let helper = WindowHelper {
                path,
                team_id,
                codesign: "/usr/bin/codesign".into(),
            };
            helper.requirement()?;
            Some(helper)
        }
        (None, None) => None,
        _ => bail!("capture_helper and capture_team_id must be set together"),
    };
    let mut limits = Limits::default();
    if let Some(retention_seconds) = config.retention_seconds {
        if retention_seconds == 0 {
            bail!("retention_seconds must be positive");
        }
        limits.artifact_retention_ms = retention_seconds.saturating_mul(1000);
    }
    std::fs::create_dir_all(&config.service_root)?;
    let executor = ProcessExecutor {
        runner: config.runner,
        service_root: std::fs::canonicalize(&config.service_root)?,
        window: window.clone(),
    };
    Jobs::open(
        jobs::Config {
            service_root: config.service_root,
            tools: Tools {
                cube: config.cube,
                bazel: config.bazel,
                jj: config.jj,
                window,
            },
            metrics_dir: config.metrics_dir,
            limits,
            allowed_repositories: config.allowed_repositories,
        },
        Box::new(executor),
    )
}

fn private_key(path: &Path) -> Result<Vec<u8>> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
        bail!("TLS private key must be owner-only: {}", path.display());
    }
    Ok(std::fs::read(path)?)
}

fn load(path: &Path) -> Result<Trust> {
    let config = parse(path)?;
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

fn reload_config(path: &Path, security: &Security) -> Result<()> {
    let trust = load(path)?;
    security.reload(trust);
    Ok(())
}

async fn diagnose(
    endpoint: String,
    server_name: String,
    ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
    plan_version: u32,
    require: Vec<String>,
) -> Result<()> {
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
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    match Cli::parse().command {
        Command::Serve { listen, config } => {
            tracing_subscriber::fmt().with_writer(std::io::stderr).init();
            let security = Security::new(load(&config).context("load capture trust configuration")?);
            let listener = tokio::net::TcpListener::bind(listen).await?;
            let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let reload = security.clone();
            let jobs = parse(&config)?
                .runner
                .map(open_jobs)
                .transpose()
                .context("open capture jobs")?
                .map(Arc::new);
            let shutdown = async move {
                loop {
                    tokio::select! {
                        _ = hup.recv() => match reload_config(&config, &reload) {
                            Ok(()) => eprintln!("capture trust and policy reloaded"),
                            Err(error) => eprintln!("capture trust reload rejected; retaining previous configuration: {error:#}"),
                        },
                        _ = term.recv() => break,
                        _ = tokio::signal::ctrl_c() => break,
                    }
                }
            };
            match jobs {
                Some(jobs) => capture_service::serve_jobs(listener, security, jobs, shutdown).await?,
                None => capture_service::serve(listener, security, shutdown).await?,
            }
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
            diagnose(endpoint, server_name, ca, cert, key, plan_version, require).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
        SanType,
    };
    use serde_json::json;
    use tokio::sync::oneshot;

    use super::*;

    const HOST: &str = "capture.test";
    const ALLOWED: &str = "urn:capture:client:engine-a";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("capture-service-cli-test-{label}-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, bytes: &[u8], mode: u32) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Fixture {
        dir: TempDir,
        ca_path: PathBuf,
        server_cert_path: PathBuf,
        server_key_path: PathBuf,
        client_cert_path: PathBuf,
        client_key_path: PathBuf,
        other_client_cert_path: PathBuf,
        other_client_key_path: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let dir = TempDir::new(label);
            let mut ca_params = CertificateParams::default();
            ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
            let ca = CertifiedIssuer::self_signed(ca_params, KeyPair::generate().unwrap()).unwrap();

            let sign = |san: SanType, eku: ExtendedKeyUsagePurpose| {
                let mut params = CertificateParams::default();
                params.subject_alt_names = vec![san];
                params.extended_key_usages = vec![eku];
                params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
                let key = KeyPair::generate().unwrap();
                (params.signed_by(&key, &ca).unwrap().pem(), key.serialize_pem())
            };

            let (server_cert, server_key) = sign(
                SanType::DnsName(HOST.try_into().unwrap()),
                ExtendedKeyUsagePurpose::ServerAuth,
            );
            let (client_cert, client_key) = sign(
                SanType::URI(ALLOWED.try_into().unwrap()),
                ExtendedKeyUsagePurpose::ClientAuth,
            );
            let (other_cert, other_key) = sign(
                SanType::URI("urn:capture:client:other".try_into().unwrap()),
                ExtendedKeyUsagePurpose::ClientAuth,
            );

            let ca_path = dir.write("ca.pem", ca.pem().as_bytes(), 0o644);
            let server_cert_path = dir.write("server.pem", server_cert.as_bytes(), 0o644);
            let server_key_path = dir.write("server.key", server_key.as_bytes(), 0o600);
            let client_cert_path = dir.write("client.pem", client_cert.as_bytes(), 0o644);
            let client_key_path = dir.write("client.key", client_key.as_bytes(), 0o600);
            let other_client_cert_path = dir.write("other-client.pem", other_cert.as_bytes(), 0o644);
            let other_client_key_path = dir.write("other-client.key", other_key.as_bytes(), 0o600);

            Self {
                dir,
                ca_path,
                server_cert_path,
                server_key_path,
                client_cert_path,
                client_key_path,
                other_client_cert_path,
                other_client_key_path,
            }
        }

        fn write_config(&self, name: &str, allowed: &[&str]) -> PathBuf {
            let body = serde_json::to_vec(&json!({
                "hostname": HOST,
                "cert": self.server_cert_path,
                "key": self.server_key_path,
                "client_ca": self.ca_path,
                "allowed_identities": allowed,
            }))
            .unwrap();
            self.dir.write(name, &body, 0o600)
        }
    }

    #[test]
    fn private_key_enforces_owner_only_permissions() {
        let dir = TempDir::new("privkey");
        let path = dir.write("key.pem", b"secret-key", 0o600);
        assert_eq!(private_key(&path).unwrap(), b"secret-key");

        for mode in [0o640, 0o604, 0o644, 0o660] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let err = private_key(&path).unwrap_err();
            assert!(
                err.to_string().contains("TLS private key must be owner-only"),
                "mode {mode:o}: {err:#}"
            );
        }
    }

    #[test]
    fn load_validates_config_paths_unknown_fields_and_key_permissions() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let fixture = Fixture::new("load");

        let valid = fixture.write_config("valid.json", &[ALLOWED]);
        load(&valid).unwrap();

        for (label, field) in [("rel_cert", "cert"), ("rel_key", "key"), ("rel_ca", "client_ca")] {
            let mut value = json!({
                "hostname": HOST,
                "cert": fixture.server_cert_path,
                "key": fixture.server_key_path,
                "client_ca": fixture.ca_path,
                "allowed_identities": [ALLOWED],
            });
            value[field] = json!("relative/file.pem");
            let path = fixture
                .dir
                .write(&format!("{label}.json"), &serde_json::to_vec(&value).unwrap(), 0o600);
            let err = load(&path).err().expect("relative path must be rejected");
            assert!(err.to_string().contains("TLS file paths must be absolute"), "{err:#}");
        }

        let unknown_field = fixture.dir.write(
            "unknown.json",
            &serde_json::to_vec(&json!({
                "hostname": HOST,
                "cert": fixture.server_cert_path,
                "key": fixture.server_key_path,
                "client_ca": fixture.ca_path,
                "allowed_identities": [ALLOWED],
                "unexpected": true,
            }))
            .unwrap(),
            0o600,
        );
        assert!(load(&unknown_field).is_err());

        std::fs::set_permissions(&fixture.server_key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = load(&valid).err().expect("loose key permissions must be rejected");
        assert!(
            err.to_string().contains("TLS private key must be owner-only"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn reload_config_updates_policy_and_retains_previous_on_error() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let fixture = Fixture::new("reload");
        let config_path = fixture.write_config("config.json", &[ALLOWED]);

        let security = Security::new(load(&config_path).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(capture_service::serve(listener, security.clone(), async {
            let _ = stopped.await;
        }));

        let tls = ClientTlsConfig::new()
            .domain_name(HOST)
            .ca_certificate(Certificate::from_pem(std::fs::read(&fixture.ca_path).unwrap()))
            .identity(Identity::from_pem(
                std::fs::read(&fixture.client_cert_path).unwrap(),
                std::fs::read(&fixture.client_key_path).unwrap(),
            ));
        let channel = Endpoint::from_shared(format!("https://{addr}"))
            .unwrap()
            .tls_config(tls)
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = CaptureServiceClient::new(channel);
        client.health(HealthRequest::default()).await.unwrap();

        // Invalid config reload is rejected and retains previous policy.
        std::fs::write(&config_path, b"{\"unknown\": true}").unwrap();
        assert!(reload_config(&config_path, &security).is_err());
        client.health(HealthRequest::default()).await.unwrap();

        // Valid config reload removing the client identity takes effect immediately.
        fixture.write_config("config.json", &[]);
        reload_config(&config_path, &security).unwrap();
        let status = client.health(HealthRequest::default()).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::PermissionDenied);

        drop(client);
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn diagnose_validates_endpoint_key_mode_contract_and_readiness() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let fixture = Fixture::new("diagnose");
        let config_path = fixture.write_config("config.json", &[ALLOWED]);

        let security = Security::new(load(&config_path).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(capture_service::serve(listener, security, async {
            let _ = stopped.await;
        }));

        // Non-https endpoint is rejected before dialing.
        let err = diagnose(
            format!("http://{addr}"),
            HOST.into(),
            fixture.ca_path.clone(),
            fixture.client_cert_path.clone(),
            fixture.client_key_path.clone(),
            capture_protocol::PLAN_VERSION,
            vec![],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("https endpoint"), "{err:#}");

        // Incompatible plan version exits with contract error.
        let err = diagnose(
            format!("https://{addr}"),
            HOST.into(),
            fixture.ca_path.clone(),
            fixture.client_cert_path.clone(),
            fixture.client_key_path.clone(),
            999,
            vec![],
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("host does not support the requested contract"),
            "{err:#}"
        );

        // Unsupported required capability exits with contract error.
        let err = diagnose(
            format!("https://{addr}"),
            HOST.into(),
            fixture.ca_path.clone(),
            fixture.client_cert_path.clone(),
            fixture.client_key_path.clone(),
            capture_protocol::PLAN_VERSION,
            vec!["window-capture/1".into()],
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("host does not support the requested contract"),
            "{err:#}"
        );

        // Compatible contract reports unavailable because no durable runner is connected.
        let err = diagnose(
            format!("https://{addr}"),
            HOST.into(),
            fixture.ca_path.clone(),
            fixture.client_cert_path.clone(),
            fixture.client_key_path.clone(),
            capture_protocol::PLAN_VERSION,
            vec!["plan-validation/1".into()],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("capture unavailable:"), "{err:#}");
        assert!(err.to_string().contains(capture_service::RUNNER_UNAVAILABLE), "{err:#}");

        // Disallowed client identity fails authorization.
        let err = diagnose(
            format!("https://{addr}"),
            HOST.into(),
            fixture.ca_path.clone(),
            fixture.other_client_cert_path.clone(),
            fixture.other_client_key_path.clone(),
            capture_protocol::PLAN_VERSION,
            vec![],
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("permission") || err.to_string().contains("PermissionDenied"),
            "{err:#}"
        );

        // Loose client key permissions are rejected.
        std::fs::set_permissions(&fixture.client_key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = diagnose(
            format!("https://{addr}"),
            HOST.into(),
            fixture.ca_path.clone(),
            fixture.client_cert_path.clone(),
            fixture.client_key_path.clone(),
            capture_protocol::PLAN_VERSION,
            vec![],
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("TLS private key must be owner-only"),
            "{err:#}"
        );

        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
