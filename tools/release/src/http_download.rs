//! Bounded HTTP asset download with connect, stall, and overall timeouts.
//!
//! Used by `release publish` to verify uploaded release assets without shelling
//! out to `gh release download`, which has no stall timeout on a hung TCP
//! connection.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, USER_AGENT};
use tempfile::NamedTempFile;

/// Timeout and retry bounds for one asset download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadConfig {
    pub connect_timeout: Duration,
    pub stall_timeout: Duration,
    pub overall_timeout: Duration,
    pub max_attempts: usize,
    pub base_backoff: Duration,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(30),
            stall_timeout: Duration::from_secs(30),
            overall_timeout: Duration::from_secs(300),
            max_attempts: 3,
            base_backoff: Duration::from_secs(5),
        }
    }
}

/// One HTTP download request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRequest {
    pub url: String,
    pub destination: PathBuf,
    pub auth_token: Option<String>,
    pub accept: Option<String>,
    pub config: DownloadConfig,
}

#[derive(Debug)]
enum AttemptOutcome {
    Success,
    Transient(String),
    Permanent(String),
}

fn tokio_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime for release downloads")
    })
}

fn ensure_rustls_provider() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Downloads `request.url` to `request.destination` with connect, stall, and
/// overall timeouts, retrying transient failures up to `max_attempts`.
///
/// Each attempt writes to a fresh temporary file in the destination's parent
/// directory and atomically persists it on success, so failed or partial
/// attempts never pollute retries or leave truncated files behind.
pub fn download_with_retry(request: &DownloadRequest) -> std::result::Result<(), String> {
    let attempts = request.config.max_attempts.max(1);
    let mut last_error = String::new();

    for attempt in 1..=attempts {
        match tokio_runtime().block_on(download_once(request)) {
            AttemptOutcome::Success => return Ok(()),
            AttemptOutcome::Permanent(error) => {
                return Err(format!(
                    "download {} failed (non-retryable, attempt {attempt}/{attempts}): {error}",
                    request.url
                ));
            }
            AttemptOutcome::Transient(error) => {
                last_error = error;
                if attempt < attempts {
                    let delay = request.config.base_backoff.saturating_mul(attempt as u32);
                    eprintln!(
                        "download {} attempt {attempt}/{attempts} failed: {last_error}; retrying in {:.1}s",
                        request.url,
                        delay.as_secs_f64()
                    );
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                }
            }
        }
    }

    Err(format!(
        "download {} failed after {attempts} attempts: {last_error}",
        request.url
    ))
}

async fn download_once(request: &DownloadRequest) -> AttemptOutcome {
    ensure_rustls_provider();

    let client = match reqwest::Client::builder()
        .connect_timeout(request.config.connect_timeout)
        .read_timeout(request.config.stall_timeout)
        .timeout(request.config.overall_timeout)
        .build()
    {
        Ok(client) => client,
        Err(error) => return AttemptOutcome::Permanent(format!("could not build HTTP client: {error}")),
    };

    let parent = request
        .destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut temp = match NamedTempFile::new_in(parent) {
        Ok(file) => file,
        Err(error) => {
            return AttemptOutcome::Permanent(format!("could not create temp file in {}: {error}", parent.display()));
        }
    };

    let mut builder = client.get(&request.url).header(USER_AGENT, "mono-release/0.1");
    if let Some(accept) = &request.accept {
        builder = builder.header(ACCEPT, accept);
    }
    if let Some(token) = &request.auth_token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }

    let transfer = async {
        let mut response = builder.send().await.map_err(classify_reqwest_error)?;
        let status = response.status();
        if !status.is_success() {
            let message = format!("HTTP {status}");
            if is_transient_status(status) {
                return Err(AttemptOutcome::Transient(message));
            }
            return Err(AttemptOutcome::Permanent(message));
        }

        loop {
            let chunk = tokio::time::timeout(request.config.stall_timeout, response.chunk())
                .await
                .map_err(|_| {
                    AttemptOutcome::Transient(format!(
                        "stalled: no data received for {}ms",
                        request.config.stall_timeout.as_millis()
                    ))
                })?
                .map_err(classify_reqwest_error)?;
            let Some(bytes) = chunk else {
                break;
            };
            temp.write_all(&bytes)
                .map_err(|error| AttemptOutcome::Permanent(format!("write failed: {error}")))?;
        }

        temp.flush()
            .map_err(|error| AttemptOutcome::Permanent(format!("flush failed: {error}")))?;
        Ok::<(), AttemptOutcome>(())
    };

    match tokio::time::timeout(request.config.overall_timeout, transfer).await {
        Ok(Ok(())) => match temp.persist(&request.destination) {
            Ok(_) => AttemptOutcome::Success,
            Err(error) => AttemptOutcome::Permanent(format!(
                "could not persist download to {}: {}",
                request.destination.display(),
                error.error
            )),
        },
        Ok(Err(outcome)) => outcome,
        Err(_) => AttemptOutcome::Transient(format!(
            "overall transfer timed out after {}ms",
            request.config.overall_timeout.as_millis()
        )),
    }
}

fn classify_reqwest_error(error: reqwest::Error) -> AttemptOutcome {
    if error.is_timeout() {
        AttemptOutcome::Transient(format!("request timed out: {error}"))
    } else {
        AttemptOutcome::Transient(error.to_string())
    }
}

fn is_transient_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::REQUEST_TIMEOUT
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn fast_config(max_attempts: usize) -> DownloadConfig {
        DownloadConfig {
            connect_timeout: Duration::from_secs(2),
            stall_timeout: Duration::from_millis(120),
            overall_timeout: Duration::from_millis(500),
            max_attempts,
            base_backoff: Duration::from_millis(10),
        }
    }

    async fn spawn_test_server<F, Fut>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(tokio::net::TcpStream, usize) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let counter = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let attempt = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    handler(stream, attempt).await;
                });
            }
        });
        (format!("http://{addr}/asset.bin"), handle)
    }

    async fn read_request_headers(stream: &mut tokio::net::TcpStream) {
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf).await;
    }

    #[test]
    fn stalls_then_retries_and_succeeds() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (url, server) = rt.block_on(spawn_test_server(|mut stream, attempt| async move {
            read_request_headers(&mut stream).await;
            if attempt == 1 {
                // Accept connection, send headers and partial body, then stall indefinitely.
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello")
                    .await;
                let _ = stream.flush().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            } else {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello world")
                    .await;
                let _ = stream.flush().await;
            }
        }));

        let dir = tempdir().expect("tempdir");
        let dest = dir.path().join("asset.bin");
        let request = DownloadRequest {
            url,
            destination: dest.clone(),
            auth_token: None,
            accept: None,
            config: fast_config(3),
        };

        download_with_retry(&request).expect("second attempt should succeed after stall");
        assert_eq!(std::fs::read(&dest).expect("read downloaded file"), b"hello world");
        server.abort();
    }

    #[test]
    fn fails_with_503_once_then_succeeds() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (url, server) = rt.block_on(spawn_test_server(|mut stream, attempt| async move {
            read_request_headers(&mut stream).await;
            if attempt == 1 {
                let _ = stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                    .await;
            } else {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\npayload")
                    .await;
            }
            let _ = stream.flush().await;
        }));

        let dir = tempdir().expect("tempdir");
        let dest = dir.path().join("asset.bin");
        let request = DownloadRequest {
            url,
            destination: dest.clone(),
            auth_token: None,
            accept: None,
            config: fast_config(3),
        };

        download_with_retry(&request).expect("retry after 503 should succeed");
        assert_eq!(std::fs::read(&dest).expect("read downloaded file"), b"payload");
        server.abort();
    }

    #[test]
    fn persistent_stall_exhausts_retries_with_clear_error() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (url, server) = rt.block_on(spawn_test_server(|mut stream, _attempt| async move {
            read_request_headers(&mut stream).await;
            // Accept connection and never send a byte.
            tokio::time::sleep(Duration::from_secs(5)).await;
        }));

        let dir = tempdir().expect("tempdir");
        let dest = dir.path().join("asset.bin");
        let request = DownloadRequest {
            url: url.clone(),
            destination: dest.clone(),
            auth_token: None,
            accept: None,
            config: fast_config(3),
        };

        let error = download_with_retry(&request).expect_err("persistent stall must fail");
        assert!(error.contains(&url), "error should name URL: {error}");
        assert!(error.contains("3 attempts"), "error should name attempts: {error}");
        assert!(!dest.exists(), "failed download must not leave destination file");
        server.abort();
    }

    #[test]
    fn overall_timeout_fires_even_when_server_trickles_bytes() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (url, server) = rt.block_on(spawn_test_server(|mut stream, _attempt| async move {
            read_request_headers(&mut stream).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n")
                .await;
            for _ in 0..50 {
                if stream.write_all(b"x").await.is_err() {
                    break;
                }
                let _ = stream.flush().await;
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }));

        let dir = tempdir().expect("tempdir");
        let dest = dir.path().join("asset.bin");
        let request = DownloadRequest {
            url,
            destination: dest,
            auth_token: None,
            accept: None,
            config: DownloadConfig {
                connect_timeout: Duration::from_secs(2),
                stall_timeout: Duration::from_millis(200),
                overall_timeout: Duration::from_millis(120),
                max_attempts: 2,
                base_backoff: Duration::from_millis(10),
            },
        };

        let error = download_with_retry(&request).expect_err("slow trickle must hit overall timeout");
        assert!(error.contains("2 attempts"), "{error}");
        assert!(error.contains("timed out"), "{error}");
        server.abort();
    }
}
