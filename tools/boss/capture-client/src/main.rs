//! Operator caller; credentials are file paths and never printed.
use anyhow::{Context, Result};
use capture_client::{COMPLETED_RETENTION_MS, ConfigFiles, Router, request_uuid};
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
    /// Takes exclusive ownership of the journal.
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
        /// Absolute job deadline as Unix milliseconds. Defaults to now plus one
        /// hour. Pass the printed value with the same `--request-id` to replay.
        #[arg(long)]
        deadline_unix_ms: Option<u64>,
    },
    /// Query the pinned host. Opens the journal read-only, so it can inspect a
    /// live consumer's journal.
    Status { request_id: String },
    /// Cancel the pinned job. Opens the journal read-only, so it can inspect a
    /// live consumer's journal.
    Cancel { request_id: String },
    /// Stream events from the pinned host. Opens the journal read-only, so it
    /// can inspect a live consumer's journal.
    Watch {
        request_id: String,
        #[arg(long, default_value_t = 0)]
        cursor: u64,
    },
    /// Resume into a caller-selected partial file, verifying size and digest.
    /// Opens the journal read-only, so it can inspect a live consumer's journal.
    Download {
        request_id: String,
        artifact: String,
        output: PathBuf,
    },
    /// Drop completed journal mappings older than the given age. Unresolved
    /// requests are kept so a replay can still find its host. Takes exclusive
    /// ownership of the journal.
    Archive {
        #[arg(long, default_value_t = COMPLETED_RETENTION_MS / 1000)]
        older_than_seconds: u64,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_writer(std::io::stderr).init();
    let args = Args::parse();
    let config = ConfigFiles {
        inventory: args.inventory,
        certificate: args.certificate,
        private_key: args.private_key,
        ca: args.ca,
    };
    let router = match &args.action {
        Action::Submit { .. } | Action::Archive { .. } => Router::open(config, &args.journal)?,
        _ => Router::open_read_only(config, &args.journal)?,
    };
    let deadline = Instant::now() + Duration::from_secs(args.timeout_seconds);
    match args.action {
        Action::Submit {
            repository,
            commit,
            plan,
            render_profile,
            request_id,
            deadline_unix_ms,
        } => {
            let request_id = request_uuid(&request_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()))?;
            let now_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
            let deadline_unix_ms = deadline_unix_ms.unwrap_or(now_ms.saturating_add(3_600_000));
            println!("request_id={request_id}");
            println!("deadline_unix_ms={deadline_unix_ms}");
            let request = submit_job_request(
                request_id,
                repository,
                commit,
                tokio::fs::read(plan).await?,
                render_profile,
                deadline_unix_ms,
            );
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
        Action::Archive { older_than_seconds } => {
            let removed = router.archive_completed(Duration::from_secs(older_than_seconds))?;
            println!("archived={removed}");
        }
    }
    Ok(())
}

fn submit_job_request(
    request_id: String,
    repository: String,
    commit: String,
    plan_json: Vec<u8>,
    render_profile: String,
    deadline_unix_ms: u64,
) -> SubmitJobRequest {
    SubmitJobRequest {
        request_uuid: request_id,
        source: Some(PinnedSource {
            repository,
            commit_sha: commit,
            ..Default::default()
        }),
        plan_json,
        required_render_profile: render_profile,
        deadlines: Some(Deadlines {
            absolute_unix_ms: deadline_unix_ms,
            preparation_ms: 300_000,
            build_ms: 1_800_000,
            capture_ms: 300_000,
            cleanup_ms: 60_000,
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use capture_protocol::request::request_hash;

    #[test]
    fn the_same_deadline_and_payload_hash_on_replay() {
        let first = submit_job_request(
            "00000000-0000-4000-8000-000000000001".into(),
            "mono".into(),
            "a".repeat(40),
            b"{}".to_vec(),
            String::new(),
            1_700_000_000_000,
        );
        let replay = submit_job_request(
            "00000000-0000-4000-8000-000000000001".into(),
            "mono".into(),
            "a".repeat(40),
            b"{}".to_vec(),
            String::new(),
            1_700_000_000_000,
        );
        assert_eq!(request_hash(&first), request_hash(&replay));
        let shifted = submit_job_request(
            first.request_uuid.clone(),
            "mono".into(),
            "a".repeat(40),
            b"{}".to_vec(),
            String::new(),
            1_700_000_000_001,
        );
        assert_ne!(request_hash(&first), request_hash(&shifted));
    }
}
