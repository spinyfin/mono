use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicU64};

use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use md5::Md5;
use sha2::{Digest, Sha256};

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
            Self::Bytes(bytes) => http_upload::body(std::io::Cursor::new(bytes.clone()), progress),
            Self::File(path) => http_upload::body(tokio::fs::File::open(path).await?, progress),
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

/// Uses the same bounded progress policy as GitHub release uploads.
pub(crate) async fn send(
    request: reqwest::RequestBuilder,
    upload: Option<(Arc<AtomicU64>, u64)>,
) -> Result<reqwest::Response> {
    let Some((progress, total)) = upload else {
        return request.send().await.map_err(transport_error);
    };
    http_upload::observe(
        "R2",
        &http_upload::UploadConfig::default(),
        &progress,
        total,
        tokio::time::Instant::now(),
        async { request.send().await.map_err(|error| transport_error(error).to_string()) },
    )
    .await
    .map_err(anyhow::Error::msg)
}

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

#[cfg(test)]
#[tokio::test]
async fn byte_payload_counts_transport_progress_while_waiting_for_response() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            headers.push(socket.read_u8().await.unwrap());
        }
        let mut bytes = [0; 4];
        socket.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"body");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });
    let progress = Arc::new(AtomicU64::new(0));
    let body = Payload::Bytes(b"body".to_vec()).body(progress.clone()).await.unwrap();
    // Exercise real body polling before starting the tiny guard windows. DNS,
    // connection setup and executor scheduling are not what this test measures.
    let response = reqwest::Client::new()
        .put(url)
        .header("content-length", 4)
        .body(body)
        .send()
        .await
        .unwrap();
    server.await.unwrap();
    tokio::time::pause();
    let config = http_upload::UploadConfig {
        low_speed_window: Duration::from_millis(20),
        progress_interval: Duration::from_millis(5),
        response_timeout: Duration::from_secs(2),
        ..Default::default()
    };
    let response = http_upload::observe("test", &config, &progress, 4, tokio::time::Instant::now(), async {
        // The counter produced by the real upload must permit a response wait
        // longer than the body-stall window, independent of host scheduling.
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(response)
    })
    .await
    .unwrap();
    assert!(response.status().is_success());
    assert_eq!(progress.load(Ordering::Relaxed), 4);
}
