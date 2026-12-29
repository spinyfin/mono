//! Credential-free reads from R2's public domain (`boss/latest.json` and
//! versioned release zips).

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use reqwest::StatusCode;
use tokio::io::AsyncWriteExt;

use crate::http_runtime::tokio_runtime;
use crate::runner::STALL_TIMEOUT;

const METADATA_ATTEMPTS: usize = 3;
const DOWNLOAD_ATTEMPTS: usize = 3;
const METADATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const METADATA_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_HEADER_TIMEOUT: Duration = Duration::from_secs(60);
const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);
const MAX_METADATA_BYTES: usize = 4 * 1024 * 1024;
const USER_AGENT: &str = "mono-release/0.1";

/// Fetches a small public object (such as `boss/latest.json`).
///
/// Returns `Ok(None)` on HTTP 404 (meaning nothing has shipped yet). Retries
/// transient transport errors and 5xx / 408 / 429 responses.
pub(crate) fn fetch_bytes(url: &str) -> Result<Option<Vec<u8>>> {
    tokio_runtime().block_on(fetch_bytes_with_backoff(url, Duration::from_secs(2)))
}

async fn fetch_bytes_with_backoff(url: &str, base_backoff: Duration) -> Result<Option<Vec<u8>>> {
    http_retry::ensure_rustls_provider();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(METADATA_CONNECT_TIMEOUT)
        .timeout(METADATA_TIMEOUT)
        .build()
        .context("could not build HTTP client for public R2 read")?;

    enum FetchError {
        Retryable(String),
        Fatal(anyhow::Error),
    }

    http_retry::retry_typed(
        METADATA_ATTEMPTS as u32,
        |_attempt| {
            let client = &client;
            async move {
                let response = client
                    .get(url)
                    .header(reqwest::header::USER_AGENT, USER_AGENT)
                    .header(reqwest::header::CACHE_CONTROL, "no-cache")
                    .send()
                    .await;
                match response {
                    Ok(response) => {
                        let status = response.status();
                        if status == StatusCode::NOT_FOUND {
                            return Ok(None);
                        }
                        if status == StatusCode::OK {
                            match read_bounded_body(response).await {
                                Ok(bytes) => Ok(Some(bytes)),
                                Err(error) => Err(FetchError::Retryable(format!("{error:#}"))),
                            }
                        } else if is_retryable_status(status) {
                            Err(FetchError::Retryable(format!("HTTP {}", status.as_u16())))
                        } else {
                            Err(FetchError::Fatal(anyhow::anyhow!(
                                "public R2 GET {url} failed: HTTP {}",
                                status.as_u16()
                            )))
                        }
                    }
                    Err(error) => Err(FetchError::Retryable(format!(
                        "{:#}",
                        anyhow::Error::new(error.without_url())
                    ))),
                }
            }
        },
        |err| matches!(err, FetchError::Retryable(_)),
        |_err, attempt| http_retry::exponential_delay(base_backoff, Duration::MAX, attempt.saturating_sub(1)),
        |attempt, max_attempts, err, delay| {
            if let FetchError::Retryable(last_error) = err {
                eprintln!(
                    "public R2 GET {url} attempt {attempt}/{max_attempts} failed ({last_error}); retrying in {}s",
                    delay.as_secs()
                );
            }
        },
    )
    .await
    .map_err(|err| match err {
        FetchError::Fatal(error) => error,
        FetchError::Retryable(last_error) => {
            anyhow::anyhow!("public R2 GET {url} failed after {METADATA_ATTEMPTS} attempts: {last_error}")
        }
    })
}

/// Streams a public R2 object to `dest`, checking `expected_size` and bounding
/// stalls without buffering the whole file in memory.
pub(crate) fn download_file(url: &str, dest: &Path, expected_size: u64) -> Result<()> {
    tokio_runtime().block_on(download_file_with_config(
        url,
        dest,
        expected_size,
        STALL_TIMEOUT,
        Duration::from_secs(5),
    ))
}

async fn download_file_with_config(
    url: &str,
    dest: &Path,
    expected_size: u64,
    stall_timeout: Duration,
    base_backoff: Duration,
) -> Result<()> {
    http_retry::ensure_rustls_provider();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .build()
        .context("could not build HTTP client for public R2 download")?;

    http_retry::retry_typed(
        DOWNLOAD_ATTEMPTS as u32,
        |attempt| {
            let client = &client;
            async move {
                eprintln!("R2 download {url} attempt {attempt}/{DOWNLOAD_ATTEMPTS} ({expected_size} bytes)");
                match download_once(client, url, dest, expected_size, stall_timeout).await {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        let _ = std::fs::remove_file(dest);
                        Err(error)
                    }
                }
            }
        },
        |error| error.downcast_ref::<NonRetryableDownload>().is_none(),
        |_error, attempt| http_retry::exponential_delay(base_backoff, Duration::MAX, attempt.saturating_sub(1)),
        |attempt, max_attempts, error, delay| {
            eprintln!(
                "R2 download attempt {attempt}/{max_attempts} failed: {error:#}; retrying in {}s",
                delay.as_secs()
            );
        },
    )
    .await
    .map_err(|error| {
        if error.downcast_ref::<NonRetryableDownload>().is_some() {
            error
        } else {
            anyhow::anyhow!("R2 download {url} failed after {DOWNLOAD_ATTEMPTS} attempts: {error:#}")
        }
    })
}

#[derive(Debug)]
struct NonRetryableDownload(String);

impl std::fmt::Display for NonRetryableDownload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NonRetryableDownload {}

async fn download_once(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected_size: u64,
    stall_timeout: Duration,
) -> Result<()> {
    let started = Instant::now();
    let mut response = tokio::time::timeout(
        DOWNLOAD_HEADER_TIMEOUT,
        client.get(url).header(reqwest::header::USER_AGENT, USER_AGENT).send(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for response headers from {url}"))?
    .map_err(|error| {
        anyhow::anyhow!(
            "download transport failed: {:#}",
            anyhow::Error::new(error.without_url())
        )
    })?;

    let status = response.status();
    if status != StatusCode::OK {
        if is_retryable_status(status) {
            bail!("HTTP {}", status.as_u16());
        }
        return Err(NonRetryableDownload(format!("public R2 GET {url} returned HTTP {}", status.as_u16())).into());
    }

    if let Some(length_header) = response.headers().get(reqwest::header::CONTENT_LENGTH) {
        let content_length: u64 = length_header
            .to_str()
            .context("invalid Content-Length header from R2")?
            .parse()
            .context("invalid Content-Length value from R2")?;
        if content_length != expected_size {
            return Err(NonRetryableDownload(format!(
                "R2 reported Content-Length {content_length} bytes for {url}, expected {expected_size}"
            ))
            .into());
        }
    }

    let mut file = tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("could not create {}", dest.display()))?;
    let mut written: u64 = 0;
    let mut last_log = Instant::now();
    loop {
        let chunk = tokio::time::timeout(stall_timeout, response.chunk())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "R2 download stalled after {written}/{expected_size} bytes (no data for {}s)",
                    stall_timeout.as_secs()
                )
            })?
            .map_err(|error| {
                anyhow::anyhow!(
                    "R2 download interrupted after {written}/{expected_size} bytes: {:#}",
                    anyhow::Error::new(error.without_url())
                )
            })?;
        let Some(chunk) = chunk else {
            break;
        };
        written = written
            .checked_add(chunk.len() as u64)
            .context("download size overflow")?;
        if written > expected_size {
            return Err(NonRetryableDownload(format!(
                "R2 sent more than the expected {expected_size} bytes for {url}"
            ))
            .into());
        }
        file.write_all(&chunk)
            .await
            .with_context(|| format!("could not write {}", dest.display()))?;
        if last_log.elapsed() >= PROGRESS_INTERVAL {
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            eprintln!(
                "R2 download progress: {written}/{expected_size} bytes in {elapsed:.1}s (avg {:.0} B/s)",
                written as f64 / elapsed
            );
            last_log = Instant::now();
        }
    }
    file.flush()
        .await
        .with_context(|| format!("could not flush {}", dest.display()))?;
    ensure!(
        written == expected_size,
        "R2 download truncated: got {written} bytes, expected {expected_size}"
    );
    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    eprintln!(
        "R2 download completed: {written} bytes in {elapsed:.1}s (avg {:.0} B/s)",
        written as f64 / elapsed
    );
    Ok(())
}

async fn read_bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| anyhow::anyhow!("response interrupted: {:#}", anyhow::Error::new(error.without_url())))?
    {
        if bytes.len() + chunk.len() > MAX_METADATA_BYTES {
            bail!("public R2 metadata response exceeds 4 MiB");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn is_retryable_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT || status == StatusCode::TOO_MANY_REQUESTS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use tempfile::tempdir;

    fn serve_responses(responses: Vec<(u16, &'static str, Vec<u8>)>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("addr");
        let handle = std::thread::spawn(move || {
            for (status, extra_headers, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                stream.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).expect("read header");
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).expect("write header");
                stream.write_all(&body).expect("write body");
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn fetch_bytes_treats_404_as_none_and_retries_5xx() {
        let (base, server) = serve_responses(vec![
            (404, "", b"not found".to_vec()),
            (503, "", b"busy".to_vec()),
            (200, "", b"{\"ok\":true}".to_vec()),
            (403, "", b"forbidden".to_vec()),
        ]);

        let none = fetch_bytes_with_backoff(&format!("{base}/boss/latest.json"), Duration::from_millis(1))
            .await
            .expect("404 is Ok(None)");
        assert_eq!(none, None);

        let some = fetch_bytes_with_backoff(&format!("{base}/boss/latest.json"), Duration::from_millis(1))
            .await
            .expect("503 retried into 200");
        assert_eq!(some.as_deref(), Some(b"{\"ok\":true}".as_slice()));

        let err = fetch_bytes_with_backoff(&format!("{base}/boss/latest.json"), Duration::from_millis(1))
            .await
            .expect_err("403 must fail");
        assert!(err.to_string().contains("HTTP 403"), "{err:#}");

        server.join().expect("server");
    }

    #[tokio::test]
    async fn download_file_streams_retries_5xx_and_rejects_size_mismatch() {
        let payload = vec![0x5a; 128 * 1024];
        let (base, server) = serve_responses(vec![
            (502, "", b"bad gateway".to_vec()),
            (200, "", payload.clone()),
            (200, "", b"too-short".to_vec()),
        ]);
        let dir = tempdir().expect("tempdir");
        let dest = dir.path().join("Boss-1.0.1.zip");

        download_file_with_config(
            &format!("{base}/boss/v1.0.1/0123456789abcdef/Boss-1.0.1.zip"),
            &dest,
            payload.len() as u64,
            Duration::from_secs(5),
            Duration::from_millis(1),
        )
        .await
        .expect("retry succeeds");
        assert_eq!(std::fs::read(&dest).expect("read downloaded"), payload);

        let bad_dest = dir.path().join("bad.zip");
        let err = download_file_with_config(
            &format!("{base}/boss/v1.0.1/0123456789abcdef/Boss-1.0.1.zip"),
            &bad_dest,
            payload.len() as u64,
            Duration::from_secs(5),
            Duration::from_millis(1),
        )
        .await
        .expect_err("wrong Content-Length must fail immediately");
        assert!(err.to_string().contains("Content-Length"), "{err:#}");
        assert!(!bad_dest.exists(), "failed download must clean up destination");

        server.join().expect("server");
    }

    #[tokio::test]
    async fn download_file_aborts_on_stall() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).expect("read");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial");
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(400));
        });

        let dir = tempdir().expect("tempdir");
        let dest = dir.path().join("stalled.zip");
        // This test builds its own client, so it cannot rely on another test
        // having installed the provider first.
        http_retry::ensure_rustls_provider();
        let client = reqwest::Client::new();
        let err = download_once(
            &client,
            &format!("http://{addr}/zip"),
            &dest,
            100,
            Duration::from_millis(100),
        )
        .await
        .expect_err("stall must abort");
        assert!(err.to_string().contains("stalled"), "{err:#}");
        server.join().expect("server");
    }
}
