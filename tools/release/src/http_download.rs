//! Bounded HTTP asset download with connect, stall, and overall timeouts.
//!
//! Used by `release publish` to verify uploaded release assets without shelling
//! out to `gh release download`, which has no stall timeout on a hung TCP
//! connection.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, USER_AGENT};
use tempfile::NamedTempFile;

// Healthy 375 MB release verifications finish in 17–27 seconds. Allow ample
// headroom, but reconnect when a slow body would otherwise consume minutes
// under the size-based overall deadline while avoiding the no-data timeout.
const MIN_DOWNLOAD_BYTES_PER_SECOND: u64 = 1_000_000;

/// Timeout and retry bounds for one asset download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadConfig {
    pub connect_timeout: Duration,
    pub stall_timeout: Duration,
    pub overall_timeout: Duration,
    /// Retry connections that deliver data but stay below this rate for a window.
    pub min_bytes_per_second: u64,
    /// Also the interval between progress reports while receiving a body.
    pub low_speed_window: Duration,
    pub max_attempts: usize,
    pub base_backoff: Duration,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(30),
            stall_timeout: Duration::from_secs(30),
            overall_timeout: Duration::from_secs(300),
            min_bytes_per_second: MIN_DOWNLOAD_BYTES_PER_SECOND,
            low_speed_window: Duration::from_secs(30),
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
    if request.config.low_speed_window.is_zero() {
        return Err("download low_speed_window must be positive".to_owned());
    }
    let attempts = request.config.max_attempts.max(1);
    let mut last_error = String::new();

    for attempt in 1..=attempts {
        let started = Instant::now();
        eprintln!(
            "download {} attempt {attempt}/{attempts} started: connect={:.1}s stall={:.1}s overall={:.1}s minimum={} B/s over {:.1}s",
            request.url,
            request.config.connect_timeout.as_secs_f64(),
            request.config.stall_timeout.as_secs_f64(),
            request.config.overall_timeout.as_secs_f64(),
            request.config.min_bytes_per_second,
            request.config.low_speed_window.as_secs_f64(),
        );
        let outcome = tokio_runtime().block_on(download_once(request));
        eprintln!(
            "download {} attempt {attempt}/{attempts} {} after {:.1}s",
            request.url,
            if matches!(outcome, AttemptOutcome::Success) {
                "completed"
            } else {
                "failed"
            },
            started.elapsed().as_secs_f64(),
        );
        match outcome {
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

    let started = Instant::now();
    let mut received = 0_u64;
    let transfer = async {
        let mut response = builder.send().await.map_err(classify_reqwest_error)?;
        let status = response.status();
        eprintln!(
            "download {} response: status={status} host={} protocol={:?} content_length={:?} after {:.1}s",
            request.url,
            response.url().host_str().unwrap_or("unknown"),
            response.version(),
            response.content_length(),
            started.elapsed().as_secs_f64(),
        );
        if !status.is_success() {
            let message = format!("HTTP {status}");
            if is_transient_status(status) {
                return Err(AttemptOutcome::Transient(message));
            }
            return Err(AttemptOutcome::Permanent(message));
        }

        let mut window_start = tokio::time::Instant::now();
        let mut window_bytes = 0_u64;
        let mut last_data = window_start;
        loop {
            let now = tokio::time::Instant::now();
            let elapsed = now.duration_since(window_start);
            if elapsed >= request.config.low_speed_window {
                let rate = (received - window_bytes) as f64 / elapsed.as_secs_f64();
                eprintln!(
                    "download {} progress: {received} bytes in {:.1}s; last {:.1}s: {rate:.0} B/s",
                    request.url,
                    started.elapsed().as_secs_f64(),
                    elapsed.as_secs_f64(),
                );
                if rate < request.config.min_bytes_per_second as f64 {
                    return Err(AttemptOutcome::Transient(format!(
                        "slow transfer: {rate:.0} B/s over {:.1}s, below {} B/s minimum",
                        elapsed.as_secs_f64(),
                        request.config.min_bytes_per_second,
                    )));
                }
                window_start = now;
                window_bytes = received;
            }
            if now.duration_since(last_data) >= request.config.stall_timeout {
                return Err(AttemptOutcome::Transient(format!(
                    "stalled: no data received for {}ms",
                    request.config.stall_timeout.as_millis(),
                )));
            }
            // A timer must inspect throughput even while waiting for the next
            // chunk. A trickle resets the stall timer but not this window.
            let deadline =
                (window_start + request.config.low_speed_window).min(last_data + request.config.stall_timeout);
            let chunk = match tokio::time::timeout_at(deadline, response.chunk()).await {
                Ok(chunk) => chunk.map_err(classify_reqwest_error)?,
                Err(_) => continue,
            };
            let Some(bytes) = chunk else {
                break;
            };
            received += bytes.len() as u64;
            if !bytes.is_empty() {
                last_data = tokio::time::Instant::now();
            }
            temp.write_all(&bytes)
                .map_err(|error| AttemptOutcome::Permanent(format!("write failed: {error}")))?;
        }

        temp.flush()
            .map_err(|error| AttemptOutcome::Permanent(format!("flush failed: {error}")))?;
        Ok::<(), AttemptOutcome>(())
    };

    let result = tokio::time::timeout(request.config.overall_timeout, transfer).await;
    eprintln!(
        "download {} transfer ended: {received} bytes in {:.1}s",
        request.url,
        started.elapsed().as_secs_f64(),
    );
    match result {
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
    // Redirect URLs can contain signed credentials; the original asset URL is
    // already included in every diagnostic.
    let error = error.without_url();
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
            min_bytes_per_second: 10_000,
            low_speed_window: Duration::from_millis(200),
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
                ..fast_config(2)
            },
        };

        let error = download_with_retry(&request).expect_err("slow trickle must hit overall timeout");
        assert!(error.contains("2 attempts"), "{error}");
        assert!(error.contains("timed out"), "{error}");
        server.abort();
    }

    async fn trickle_body(mut stream: tokio::net::TcpStream, initial_burst: bool) {
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n")
            .await;
        if initial_burst {
            let _ = stream.write_all(&[b'x'; 16_384]).await;
        }
        loop {
            if stream.write_all(b"x").await.is_err() {
                break;
            }
            let _ = stream.flush().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn throughput_request(url: String, destination: PathBuf, max_attempts: usize) -> DownloadRequest {
        DownloadRequest {
            url,
            destination,
            auth_token: None,
            accept: None,
            config: DownloadConfig {
                stall_timeout: Duration::from_secs(2),
                overall_timeout: Duration::from_secs(5),
                ..fast_config(max_attempts)
            },
        }
    }

    #[test]
    fn slow_trickle_retries_without_waiting_for_the_overall_deadline() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let (url, server) = rt.block_on(spawn_test_server(|mut stream, attempt| async move {
            read_request_headers(&mut stream).await;
            if attempt == 1 {
                trickle_body(stream, false).await;
            } else {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\npayload")
                    .await;
            }
        }));
        let dir = tempdir().expect("tempdir");
        let request = throughput_request(url, dir.path().join("asset"), 2);
        let started = Instant::now();
        download_with_retry(&request).expect("fresh connection succeeds");
        assert_eq!(std::fs::read(&request.destination).expect("asset"), b"payload");
        assert!(
            started.elapsed() < request.config.overall_timeout,
            "must retry before the overall deadline"
        );
        server.abort();
    }

    #[test]
    fn fast_initial_burst_does_not_hide_a_slow_remaining_body() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let (url, server) = rt.block_on(spawn_test_server(|mut stream, _| async move {
            read_request_headers(&mut stream).await;
            trickle_body(stream, true).await;
        }));
        let dir = tempdir().expect("tempdir");
        let request = throughput_request(url, dir.path().join("asset"), 2);
        std::fs::write(&request.destination, b"previous complete file").expect("existing file");
        let error = download_with_retry(&request).expect_err("slow tail must exhaust retries");
        assert!(error.contains("2 attempts"), "{error}");
        assert!(error.contains("slow transfer:"), "{error}");
        assert!(error.contains("below 10000 B/s minimum"), "{error}");
        assert_eq!(
            std::fs::read(&request.destination).expect("asset"),
            b"previous complete file"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("directory").count(),
            1,
            "partial files are removed"
        );
        server.abort();
    }

    #[test]
    fn healthy_transfer_can_span_multiple_throughput_windows() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let (url, server) = rt.block_on(spawn_test_server(|mut stream, _| async move {
            read_request_headers(&mut stream).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 163840\r\n\r\n")
                .await;
            for _ in 0..10 {
                let _ = stream.write_all(&[b'x'; 16_384]).await;
                let _ = stream.flush().await;
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        }));
        let dir = tempdir().expect("tempdir");
        let request = throughput_request(url, dir.path().join("asset"), 1);
        download_with_retry(&request).expect("healthy connection stays open across windows");
        assert_eq!(std::fs::read(&request.destination).expect("asset"), vec![b'x'; 163_840]);
        server.abort();
    }

    #[test]
    fn zero_throughput_window_is_rejected_before_connecting() {
        let dir = tempdir().expect("tempdir");
        let mut request = throughput_request("http://127.0.0.1:1/asset".to_owned(), dir.path().join("asset"), 1);
        request.config.low_speed_window = Duration::ZERO;
        assert_eq!(
            download_with_retry(&request).expect_err("invalid window"),
            "download low_speed_window must be positive"
        );
    }
}
