use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use md5::Md5;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::sigv4::hex;

/// The bytes of one upload.
pub enum Payload {
    File(PathBuf),
    Bytes(Vec<u8>),
}

impl Payload {
    pub fn checksums(&self) -> Result<Checksums> {
        match self {
            Self::File(path) => Checksums::file(path),
            Self::Bytes(bytes) => Checksums::read(bytes.as_slice()),
        }
    }

    pub(crate) async fn body(&self, progress: Arc<AtomicU64>) -> Result<reqwest::Body> {
        Ok(match self {
            Self::Bytes(bytes) => bytes.clone().into(),
            Self::File(path) => {
                let file = tokio::fs::File::open(path).await?;
                reqwest::Body::wrap_stream(futures::stream::try_unfold(
                    (file, progress),
                    |(mut file, progress)| async move {
                        let mut buffer = vec![0; 64 * 1024];
                        let count = file.read(&mut buffer).await?;
                        if count == 0 {
                            return Ok::<_, std::io::Error>(None);
                        }
                        buffer.truncate(count);
                        progress.fetch_add(count as u64, Ordering::Relaxed);
                        Ok(Some((buffer, (file, progress))))
                    },
                ))
            }
        })
    }
}

#[derive(Clone)]
/// Whole-file digests sent with a PUT and checked against a later HEAD.
pub struct Checksums {
    pub size: u64,
    pub sha256: String,
    pub sha256_base64: String,
    pub md5: String,
    pub md5_base64: String,
}

impl Checksums {
    fn file(path: &Path) -> Result<Self> {
        Self::read(std::fs::File::open(path)?)
    }

    fn read(mut reader: impl Read) -> Result<Self> {
        let (mut sha, mut md5, mut size) = (Sha256::new(), Md5::new(), 0);
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            size += count as u64;
            sha.update(&buffer[..count]);
            md5.update(&buffer[..count]);
        }
        let (sha, md5) = (sha.finalize(), md5.finalize());
        Ok(Self {
            size,
            sha256: hex(&sha),
            sha256_base64: STANDARD.encode(sha),
            md5: hex(&md5),
            md5_base64: STANDARD.encode(md5),
        })
    }

    pub fn verify(&self, head: &ObjectHead) -> Result<()> {
        ensure!(head.size == self.size, "R2 object size mismatch");
        let mut verified = false;
        if let Some(sha) = &head.sha256 {
            ensure!(sha == &self.sha256_base64, "R2 SHA-256 mismatch");
            verified = true;
        }
        if let Some(etag) = &head.etag {
            let md5 = etag.trim_matches('"');
            if md5.len() == 32 && md5.bytes().all(|b| b.is_ascii_hexdigit()) {
                ensure!(md5.eq_ignore_ascii_case(&self.md5), "R2 MD5 ETag mismatch");
                verified = true;
            }
        }
        ensure!(verified, "R2 HEAD returned no whole-file checksum");
        Ok(())
    }
}

#[derive(Default, Clone)]
pub struct ObjectHead {
    pub size: u64,
    pub sha256: Option<String>,
    pub etag: Option<String>,
}

/// Sends a request. Metadata requests (`upload == None`) carry their own short
/// per-request timeout set by the caller. A streaming upload instead gets a
/// throughput guard that only applies while the body is still being read;
/// once the whole body has been handed to the transport, the server gets a
/// bounded window to answer, and the client-wide timeout bounds everything.
pub(crate) async fn send(
    request: reqwest::RequestBuilder,
    upload: Option<(Arc<AtomicU64>, u64)>,
) -> Result<reqwest::Response> {
    let sending = request.send();
    tokio::pin!(sending);
    let Some((progress, total)) = upload else {
        return sending.await.map_err(transport_error);
    };
    let (mut previous, mut idle_after_body) = (0, 0u32);
    loop {
        tokio::select! {
            result = &mut sending => return result.map_err(transport_error),
            _ = tokio::time::sleep(STALL_WINDOW) => {
                let current = progress.load(Ordering::Relaxed);
                if current >= total {
                    idle_after_body += 1;
                    if idle_after_body > RESPONSE_WINDOWS {
                        bail!("R2 did not answer within {} seconds of the upload finishing", STALL_WINDOW.as_secs() * u64::from(RESPONSE_WINDOWS));
                    }
                } else if current.saturating_sub(previous) < 64 * 1024 * STALL_WINDOW.as_secs() {
                    bail!("R2 upload stalled or remained below 64 KiB/s for 30 seconds");
                }
                previous = current;
            }
        }
    }
}

const STALL_WINDOW: Duration = Duration::from_secs(30);
const RESPONSE_WINDOWS: u32 = 4;

fn transport_error(_: reqwest::Error) -> anyhow::Error {
    anyhow::anyhow!("R2 transport failed (request details withheld)")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verification_requires_size_and_every_available_checksum() {
        let sum = Payload::Bytes(b"release".to_vec()).checksums().unwrap();
        let mut head = ObjectHead {
            size: sum.size,
            sha256: Some(sum.sha256_base64.clone()),
            etag: Some(format!("\"{}\"", sum.md5)),
        };
        sum.verify(&head).unwrap();
        head.sha256 = None;
        sum.verify(&head).unwrap();
        head.etag = Some("opaque-or-multipart-2".into());
        assert!(sum.verify(&head).is_err());
        head.sha256 = Some(sum.sha256_base64.clone());
        sum.verify(&head).unwrap();
        head.etag = Some("0".repeat(32));
        assert!(sum.verify(&head).is_err());
        head.etag = None;
        head.sha256 = Some("wrong".into());
        assert!(sum.verify(&head).is_err());
        head.sha256 = Some(sum.sha256_base64.clone());
        head.size += 1;
        assert!(sum.verify(&head).is_err());
    }
}
