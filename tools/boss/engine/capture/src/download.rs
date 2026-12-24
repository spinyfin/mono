use crate::{CaptureRuntime, internal, invalid, refusal, transport_refusal};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use boss_protocol::{CaptureArtifact, CaptureRefusal, CaptureRefusalCode, CaptureResultChunk, MAX_CAPTURE_CHUNK_BYTES};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Component, Path},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const RETENTION: Duration = Duration::from_secs(10 * 60);
const MAX_CACHED_ARTIFACTS: usize = 16;
const MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;
type Key = (String, String);
type Entry = Arc<tokio::sync::Mutex<Cached>>;

/// Whether an artifact may be transferred. A truncated text log is still
/// evidence and keeps its `complete: false` mark; anything else must be whole.
pub(crate) fn transferable(artifact: &CaptureArtifact) -> bool {
    artifact.complete || (artifact.media_type.as_deref() == Some("text/plain") && !artifact.name.ends_with(".png"))
}

struct Cached {
    downloaded: Option<(tempfile::TempDir, CaptureArtifact)>,
    touched: Instant,
}

pub(crate) struct Downloads {
    root: tempfile::TempDir,
    entries: Mutex<HashMap<Key, Entry>>,
}

impl Downloads {
    pub fn open(root: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(root)?;
        // Crash leftovers have no live index. Normal shutdown drops the root.
        for item in std::fs::read_dir(root)?.flatten() {
            if item.file_name().to_string_lossy().starts_with("capture-cache-")
                && item.metadata()?.modified()?.elapsed().is_ok_and(|age| age >= RETENTION)
            {
                std::fs::remove_dir_all(item.path())?;
            }
        }
        Ok(Self {
            root: tempfile::Builder::new().prefix("capture-cache-").tempdir_in(root)?,
            entries: Mutex::default(),
        })
    }

    fn entry(&self, id: &str, artifact: &str) -> Result<Entry, CaptureRefusal> {
        let mut entries = self.entries.lock().expect("capture downloads lock");
        entries.retain(|_, entry| {
            Arc::strong_count(entry) > 1
                || entry
                    .try_lock()
                    .map_or(true, |value| value.touched.elapsed() < RETENTION)
        });
        let key = (id.to_owned(), artifact.to_owned());
        if let Some(entry) = entries.get(&key) {
            return Ok(entry.clone());
        }
        if entries.len() >= MAX_CACHED_ARTIFACTS {
            let oldest = entries
                .iter()
                .filter(|(_, e)| Arc::strong_count(e) == 1)
                .filter_map(|(k, e)| e.try_lock().ok().map(|value| (k.clone(), value.touched)))
                .min_by_key(|(_, touched)| *touched);
            if let Some((key, _)) = oldest {
                entries.remove(&key);
            }
        }
        if entries.len() >= MAX_CACHED_ARTIFACTS {
            return Err(refusal(CaptureRefusalCode::Busy, "capture download cache is busy"));
        }
        let entry = Arc::new(tokio::sync::Mutex::new(Cached {
            downloaded: None,
            touched: Instant::now(),
        }));
        entries.insert(key, entry.clone());
        Ok(entry)
    }

    pub async fn range(
        &self,
        runtime: &dyn CaptureRuntime,
        id: &str,
        artifact: &str,
        offset: u64,
        max_bytes: u64,
    ) -> Result<CaptureResultChunk, CaptureRefusal> {
        let mut components = Path::new(artifact).components();
        if artifact.contains(['/', '\\', ':'])
            || !matches!(components.next(), Some(Component::Normal(_)))
            || components.next().is_some()
        {
            return Err(refusal(
                CaptureRefusalCode::Confinement,
                "artifact name must be a file name",
            ));
        }
        let max = max_bytes.min(MAX_CAPTURE_CHUNK_BYTES as u64) as usize;
        if max == 0 {
            return Err(invalid("max_bytes must be positive"));
        }
        let entry = self.entry(id, artifact)?;
        let mut cached = entry.lock().await;
        cached.touched = Instant::now();
        if cached.downloaded.is_none() {
            let dir = tempfile::tempdir_in(self.root.path()).map_err(internal)?;
            let partial = dir.path().join("partial");
            let metadata = runtime
                .download(id, artifact, &partial)
                .await
                .map_err(|e| transport_refusal(e, id))?;
            if metadata.name != artifact || !transferable(&metadata) || metadata.size > MAX_ARTIFACT_BYTES {
                return Err(invalid("capture artifact metadata is invalid"));
            }
            let mut file = tokio::fs::File::open(&partial).await.map_err(internal)?;
            if file.metadata().await.map_err(internal)?.len() != metadata.size {
                return Err(invalid("capture artifact size differs from its manifest"));
            }
            let mut digest = Sha256::new();
            let mut buffer = vec![0; MAX_CAPTURE_CHUNK_BYTES];
            loop {
                let n = file.read(&mut buffer).await.map_err(internal)?;
                if n == 0 {
                    break;
                }
                digest.update(&buffer[..n]);
            }
            if capture_protocol::hex(&digest.finalize()) != metadata.sha256 {
                return Err(invalid("capture artifact digest differs from its manifest"));
            }
            tokio::fs::rename(&partial, dir.path().join("complete"))
                .await
                .map_err(internal)?;
            cached.downloaded = Some((dir, metadata));
        }
        let (dir, metadata) = cached.downloaded.as_ref().expect("downloaded artifact");
        if offset > metadata.size {
            return Err(invalid("offset is past the end of the artifact"));
        }
        let mut file = tokio::fs::File::open(dir.path().join("complete"))
            .await
            .map_err(internal)?;
        file.seek(std::io::SeekFrom::Start(offset)).await.map_err(internal)?;
        let length = (metadata.size - offset).min(max as u64) as usize;
        let mut bytes = vec![0; length];
        file.read_exact(&mut bytes).await.map_err(internal)?;
        Ok(CaptureResultChunk::builder()
            .data_base64(STANDARD.encode(bytes))
            .eof(offset + length as u64 == metadata.size)
            .offset(offset)
            .sha256(metadata.sha256.clone())
            .size(metadata.size)
            .artifact(artifact)
            .request_id(id)
            .build())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CaptureService,
        fake::FakeCapture,
        tests::{ID, caller, expect_refused, request},
    };
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn failed_partial_is_removed_and_retry_is_atomically_cached() {
        let root = tempfile::tempdir().unwrap();
        let fake = FakeCapture::new();
        let service = CaptureService::open(root.path(), Some(fake.clone()), true).unwrap();
        service.handle(&caller(root.path()), request(ID)).await;
        let cache = Downloads::open(&root.path().join("range-cache")).unwrap();
        fake.download_failures.store(1, Ordering::Relaxed);
        let failed = cache.range(&*fake, ID, "board.png", 0, 4).await.unwrap_err();
        expect_refused(
            boss_protocol::FrontendEvent::CaptureRefused { refusal: failed },
            CaptureRefusalCode::Invalid,
        );
        assert_eq!(std::fs::read_dir(cache.root.path()).unwrap().count(), 0);
        let first = cache.range(&*fake, ID, "board.png", 0, 4).await.unwrap();
        let retry = cache.range(&*fake, ID, "board.png", 0, 4).await.unwrap();
        assert_eq!(first, retry);
        assert_eq!(fake.downloads.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn a_truncated_log_downloads_but_an_incomplete_image_does_not() {
        let root = tempfile::tempdir().unwrap();
        let fake = FakeCapture::new();
        let service = CaptureService::open(root.path(), Some(fake.clone()), true).unwrap();
        service.handle(&caller(root.path()), request(ID)).await;
        for (name, media_type) in [("capture.log", "text/plain"), ("board.png", "image/png")] {
            let artifact = CaptureArtifact::builder()
                .complete(false)
                .name(name)
                .media_type(media_type)
                .sha256(capture_protocol::sha256_hex(b"tail"))
                .size(4_u64)
                .build();
            fake.put_artifact(ID, artifact, b"tail".to_vec());
        }
        let cache = Downloads::open(&root.path().join("range-cache")).unwrap();
        let chunk = cache.range(&*fake, ID, "capture.log", 0, 16).await.unwrap();
        assert!(chunk.eof);
        let refused = cache.range(&*fake, ID, "board.png", 0, 16).await.unwrap_err();
        expect_refused(
            boss_protocol::FrontendEvent::CaptureRefused { refusal: refused },
            CaptureRefusalCode::Invalid,
        );
    }

    #[tokio::test]
    async fn expired_downloads_are_evicted_and_shutdown_removes_the_cache() {
        let root = tempfile::tempdir().unwrap();
        let fake = FakeCapture::new();
        let service = CaptureService::open(root.path(), Some(fake.clone()), true).unwrap();
        service.handle(&caller(root.path()), request(ID)).await;
        let cache = Downloads::open(&root.path().join("range-cache")).unwrap();
        let directory = cache.root.path().to_owned();
        cache.range(&*fake, ID, "board.png", 0, 4).await.unwrap();
        for entry in cache.entries.lock().unwrap().values() {
            entry.try_lock().unwrap().touched = Instant::now() - RETENTION;
        }
        cache.range(&*fake, ID, "board.png", 0, 4).await.unwrap();
        assert_eq!(fake.downloads.load(Ordering::Relaxed), 2);
        drop(cache);
        assert!(!directory.exists());
    }
}
