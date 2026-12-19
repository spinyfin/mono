//! Operator caller; credentials are file paths and never printed.
use anyhow::{Context, Result};
use capture_client::{ConfigFiles, Router, request_uuid};
use capture_protocol::v1::{Deadlines, PinnedSource, SubmitJobRequest};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

#[derive(Parser)]
#[command(about = "Diagnose capture routing and recover journaled requests")]
struct Args {
    #[arg(long)]
    inventory: PathBuf,
    #[arg(long)]
    certificate: PathBuf,
    #[arg(long)]
    private_key: PathBuf,
    #[arg(long)]
    ca: PathBuf,
    #[arg(long)]
    journal: PathBuf,
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=86400))]
    timeout_seconds: u64,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Submit a pinned remote revision and print its durable request ID.
    Submit {
        #[arg(long)]
        repository: String,
        #[arg(long)]
        commit: String,
        #[arg(long)]
        plan: PathBuf,
        #[arg(long, default_value = "")]
        render_profile: String,
        #[arg(long)]
        request_id: Option<String>,
    },
    Status {
        request_id: String,
    },
    Cancel {
        request_id: String,
    },
    Watch {
        request_id: String,
        #[arg(long, default_value_t = 0)]
        cursor: u64,
    },
    /// Resume into a caller-selected partial file, verifying size and digest.
    Download {
        request_id: String,
        artifact: String,
        output: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_writer(std::io::stderr).init();
    let args = Args::parse();
    let router = Router::open(
        ConfigFiles {
            inventory: args.inventory,
            certificate: args.certificate,
            private_key: args.private_key,
            ca: args.ca,
        },
        &args.journal,
    )?;
    let deadline = Instant::now() + Duration::from_secs(args.timeout_seconds);
    match args.action {
        Action::Submit {
            repository,
            commit,
            plan,
            render_profile,
            request_id,
        } => {
            let request_id = request_uuid(&request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()))?;
            println!("request_id={request_id}");
            let request = SubmitJobRequest {
                request_uuid: request_id,
                source: Some(PinnedSource {
                    repository,
                    commit_sha: commit,
                    ..Default::default()
                }),
                plan_json: tokio::fs::read(plan).await?,
                required_render_profile: render_profile,
                deadlines: Some(Deadlines {
                    absolute_unix_ms: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64 + 3_600_000,
                    preparation_ms: 300_000,
                    build_ms: 1_800_000,
                    capture_ms: 300_000,
                    cleanup_ms: 60_000,
                }),
                ..Default::default()
            };
            println!("{:?}", router.submit(request, None, deadline).await?);
        }
        Action::Status { request_id } => {
            let request_id = request_uuid(&request_id)?;
            println!("{:?}", router.status(&request_id, deadline).await?)
        }
        Action::Cancel { request_id } => {
            let request_id = request_uuid(&request_id)?;
            println!("{:?}", router.cancel(&request_id, deadline).await?)
        }
        Action::Watch { request_id, cursor } => {
            let request_id = request_uuid(&request_id)?;
            let job = router
                .watch(&request_id, cursor, deadline, |event| {
                    println!(
                        "cursor={} first_available={} state={:?} log_bytes={}",
                        event.cursor,
                        event.first_available_cursor,
                        event.job.as_ref().map(|j| j.state()),
                        event.log_chunk.len()
                    );
                    Ok(())
                })
                .await?;
            println!("{job:?}");
        }
        Action::Download {
            request_id,
            artifact,
            output,
        } => {
            let request_id = request_uuid(&request_id)?;
            let job = router.status(&request_id, deadline).await?;
            let manifest = job.manifest.context("job has no result manifest")?;
            let artifact = manifest
                .artifacts
                .iter()
                .find(|a| a.name == artifact)
                .context("artifact not found")?;
            let mut options = tokio::fs::OpenOptions::new();
            options.create(true).truncate(false).read(true).write(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(output).await?;
            router.download(&request_id, artifact, &mut file, deadline).await?;
            println!("verified {} bytes", artifact.size);
        }
    }
    Ok(())
}
