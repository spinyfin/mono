use anyhow::{Result, ensure};
use capture_protocol::{
    hex,
    source::{content_digest, validate_entries},
    v1::*,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::time::Instant;

use crate::{
    CHUNK_BYTES, Host, Router, backoff, bounded,
    config::TlsMaterial,
    router::{reference, retryable, terminal},
};

/// A frozen overlay supplied by the consumer. File paths are explicit, not
/// joined to untrusted manifest paths. The service verifies every byte's digest.
pub struct Upload {
    pub manifest: SourceManifest,
    pub files: BTreeMap<String, PathBuf>,
}

impl Upload {
    pub(crate) fn validate(&self, source: &PinnedSource) -> Result<()> {
        validate_entries(&self.manifest.entries)?;
        let base = self
            .manifest
            .base
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("upload base is required"))?;
        ensure!(
            base.repository == source.repository && base.commit_sha == source.commit_sha,
            "upload base differs from request"
        );
        ensure!(
            content_digest(base, &self.manifest.entries) == self.manifest.content_digest
                && source.tree_digest == self.manifest.content_digest,
            "upload digest differs from request"
        );
        let expected: Vec<_> = self
            .manifest
            .entries
            .iter()
            .filter(|e| matches!(e.change, Some(source_entry::Change::File(_))))
            .collect();
        ensure!(
            expected.len() == self.files.len() && expected.iter().all(|e| self.files.contains_key(&e.path)),
            "upload file mapping differs from manifest"
        );
        Ok(())
    }

    pub(crate) fn size(&self) -> Result<u64> {
        self.manifest
            .entries
            .iter()
            .try_fold(0_u64, |sum, entry| {
                sum.checked_add(match &entry.change {
                    Some(source_entry::Change::File(file)) => file.size,
                    _ => 0,
                })
            })
            .ok_or_else(|| anyhow::anyhow!("upload size overflow"))
    }

    async fn send(&self, tx: tokio::sync::mpsc::Sender<SourceChunk>, chunk_size: usize, upload_id: &str) -> Result<()> {
        let message = |body| SourceChunk {
            upload_id: upload_id.into(),
            body: Some(body),
        };
        tx.send(message(source_chunk::Body::Manifest(self.manifest.clone())))
            .await?;
        for entry in &self.manifest.entries {
            let Some(source_entry::Change::File(expected)) = &entry.change else {
                continue;
            };
            let mut file = tokio::fs::File::open(&self.files[&entry.path]).await?;
            ensure!(file.metadata().await?.is_file(), "upload input must be a regular file");
            let mut offset = 0;
            let mut digest = Sha256::new();
            loop {
                let mut data = vec![0; chunk_size];
                let n = file.read(&mut data).await?;
                data.truncate(n);
                if n == 0 {
                    break;
                }
                ensure!(offset + n as u64 <= expected.size, "upload file grew after snapshot");
                digest.update(&data);
                tx.send(message(source_chunk::Body::File(SourceFileChunk {
                    path: entry.path.clone(),
                    offset,
                    data,
                })))
                .await?;
                offset += n as u64;
            }
            ensure!(
                offset == expected.size && hex(&digest.finalize()) == expected.sha256,
                "upload file changed after snapshot"
            );
        }
        Ok(())
    }
}

impl Router {
    pub(crate) async fn upload(
        &self,
        host: &Host,
        upload: &Upload,
        limits: &Limits,
        tls: &TlsMaterial,
        deadline: Instant,
    ) -> Result<SourceHandle> {
        let bytes = upload.size()?;
        ensure!(
            bytes <= limits.upload_bytes && limits.chunk_bytes > 0,
            "upload exceeds host limits"
        );
        let chunk_size = CHUNK_BYTES.min(limits.chunk_bytes as usize);
        let mut attempt = 0;
        loop {
            ensure!(self.enabled.load(Ordering::Acquire), "remote capture is disabled");
            let result = async {
                let mut client = self.config.connect_with(tls, host, deadline).await?;
                let (tx, rx) = tokio::sync::mpsc::channel(2);
                let stream = futures::stream::unfold(rx, |mut rx| async { rx.recv().await.map(|chunk| (chunk, rx)) });
                let upload_id = uuid::Uuid::new_v4().to_string();
                let (sent, response) = tokio::time::timeout_at(deadline, async {
                    tokio::join!(upload.send(tx, chunk_size, &upload_id), client.upload_source(stream))
                })
                .await?;
                let handle = response?.into_inner();
                sent?;
                ensure!(
                    handle.verified_digest == upload.manifest.content_digest,
                    "host returned an incorrect upload digest"
                );
                Ok(handle)
            }
            .await;
            match result {
                Ok(handle) => {
                    self.count(|t| t.transfer.upload_bytes = t.transfer.upload_bytes.saturating_add(bytes));
                    return Ok(handle);
                }
                Err(error) if !retryable(&error) || attempt + 1 >= 2 => return Err(error),
                Err(_) => {
                    backoff(attempt, deadline).await?;
                    self.count(|t| t.transfer.transfer_reconnects = t.transfer.transfer_reconnects.saturating_add(1));
                    attempt += 1;
                }
            }
        }
    }

    /// Deliver ordered events with bounded memory; the callback owns log
    /// retention. Its successful return acknowledges the cursor. Explicit
    /// retention-gap events are passed through unchanged.
    pub async fn watch(
        &self,
        id: &str,
        mut cursor: u64,
        deadline: Instant,
        mut event: impl FnMut(&JobEvent) -> Result<()>,
    ) -> Result<Job> {
        let (id, host) = self.pinned(id)?;
        let mut attempt = 0;
        loop {
            let connected = async {
                let mut client = self.config.connect(&host, deadline).await?;
                bounded(deadline, async {
                    Ok(client
                        .watch_job(WatchJobRequest {
                            job: Some(reference(&id)),
                            after_cursor: cursor,
                        })
                        .await?
                        .into_inner())
                })
                .await
            }
            .await;
            match connected {
                Ok(mut stream) => loop {
                    match tokio::time::timeout_at(deadline, stream.message()).await {
                        Ok(Ok(Some(next))) => {
                            ensure!(next.cursor > cursor, "capture event cursor did not advance");
                            event(&next)?;
                            cursor = next.cursor;
                            attempt = 0;
                            if let Some(job) = &next.job {
                                tracing::info!(request_id = id, host = host.name, state = ?job.state(), cleanup_verified = job.cleanup_verified, "capture phase observed");
                            }
                            if let Some(job) = next.job.filter(terminal) {
                                self.note_terminal(&id, &job)?;
                                return Ok(job);
                            }
                        }
                        Ok(Ok(None)) => {
                            // A reconnect at a terminal cursor can legitimately
                            // return no events; ask for the durable result.
                            if let Ok(job) = self.status(&id, deadline).await
                                && terminal(&job)
                            {
                                return Ok(job);
                            }
                            break;
                        }
                        Ok(Err(status)) => {
                            let error = anyhow::Error::from(status);
                            if !retryable(&error) {
                                return Err(error);
                            }
                            break;
                        }
                        Err(_) => anyhow::bail!("capture operation deadline exceeded"),
                    }
                },
                Err(error) if !retryable(&error) => return Err(error),
                Err(_) => {}
            }
            backoff(attempt, deadline).await?;
            self.count(|t| t.transfer.watch_reconnects = t.transfer.watch_reconnects.saturating_add(1));
            attempt += 1;
        }
    }

    /// Resume a caller-owned partial file. Hash the existing prefix, request
    /// precisely its offset, verify metadata and digest, then sync. The consumer
    /// handles confined paths, PNG validation and atomic publication.
    pub async fn download(
        &self,
        id: &str,
        artifact: &Artifact,
        file: &mut tokio::fs::File,
        deadline: Instant,
    ) -> Result<()> {
        let (id, host) = self.pinned(id)?;
        let mut offset = file.metadata().await?.len();
        ensure!(offset <= artifact.size, "partial artifact is larger than its manifest");
        ensure!(artifact.sha256.len() == 64, "artifact digest is malformed");
        file.seek(std::io::SeekFrom::Start(0)).await?;
        let mut digest = Sha256::new();
        let mut buffer = vec![0; CHUNK_BYTES];
        loop {
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
        }
        let mut attempt = 0;
        loop {
            let result = async {
                let mut client = self.config.connect(&host, deadline).await?;
                let mut stream = bounded(deadline, async {
                    Ok(client
                        .read_artifact(ReadArtifactRequest {
                            job: Some(reference(&id)),
                            artifact_name: artifact.name.clone(),
                            offset,
                        })
                        .await?
                        .into_inner())
                })
                .await?;
                while let Some(chunk) = bounded(deadline, async { Ok(stream.message().await?) }).await? {
                    ensure!(
                        chunk.artifact.as_ref() == Some(artifact),
                        "artifact metadata changed during download"
                    );
                    ensure!(
                        chunk.offset == offset && chunk.data.len() as u64 <= artifact.size - offset,
                        "invalid artifact chunk offset or size"
                    );
                    file.write_all(&chunk.data).await?;
                    digest.update(&chunk.data);
                    offset += chunk.data.len() as u64;
                }
                if offset != artifact.size {
                    return Err(tonic::Status::unavailable("artifact stream ended prematurely").into());
                }
                Ok(())
            }
            .await;
            match result {
                Ok(()) => break,
                Err(error) if !retryable(&error) => return Err(error),
                Err(_) => {
                    backoff(attempt, deadline).await?;
                    self.count(|t| t.transfer.transfer_reconnects = t.transfer.transfer_reconnects.saturating_add(1));
                    attempt += 1;
                }
            }
        }
        if hex(&digest.finalize()) != artifact.sha256 {
            file.set_len(0).await?;
            anyhow::bail!("artifact digest mismatch; partial file reset");
        }
        file.sync_all().await?;
        self.count(|t| t.transfer.download_bytes = t.transfer.download_bytes.saturating_add(offset));
        tracing::info!(request_id = id, bytes = offset, "capture artifact verified");
        Ok(())
    }
}
