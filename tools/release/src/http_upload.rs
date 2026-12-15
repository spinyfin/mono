//! Streaming upload of a release asset, with observable and bounded progress.
//! Retries belong to release_api: every new POST must first remove any asset
//! left by the previous attempt, including GitHub's empty `starter` assets.

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::http_runtime::{ensure_rustls_provider, tokio_runtime};

/// Bounds for one connection, not a retry policy.
#[derive(Debug, Clone)]
pub struct UploadConfig {
    pub connect_timeout: Duration,
    pub overall_timeout: Option<Duration>,
    pub progress_interval: Duration,
    pub low_speed_window: Duration,
    pub min_bytes_per_second: u64,
    /// Includes draining the final socket buffers, which body polling cannot
    /// observe, and waiting for the server's acceptance response.
    pub response_timeout: Duration,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(30),
            // Retain the existing ceiling. Healthy 377 MB uploads take 12–44s;
            // even the degraded completed upload took 198s. Reconnect slow
            // bodies instead of spending this whole deadline on each one.
            overall_timeout: Some(Duration::from_secs(300)),
            progress_interval: Duration::from_secs(10),
            low_speed_window: Duration::from_secs(30),
            min_bytes_per_second: 1_000_000,
            // The 377.7 MB probe awaited confirmation for roughly 16s after
            // handing off its body. Leave room for slower socket drainage.
            response_timeout: Duration::from_secs(120),
        }
    }
}

/// Authentication is deliberately excluded from Debug and progress output.
pub struct UploadRequest {
    pub url: String,
    pub source: PathBuf,
    pub auth_token: String,
    pub config: UploadConfig,
}

/// Runs exactly one POST. A fresh file and connection are used for each call.
pub fn upload_once(request: &UploadRequest) -> Result<(), String> {
    if request.config.progress_interval.is_zero() || request.config.low_speed_window.is_zero() {
        return Err("upload progress_interval and low_speed_window must be positive".to_owned());
    }
    tokio_runtime().block_on(transfer(request))
}

async fn transfer(request: &UploadRequest) -> Result<(), String> {
    ensure_rustls_provider();
    let file = File::open(&request.source).map_err(|error| format!("open upload: {error}"))?;
    let total = file.metadata().map_err(|error| format!("stat upload: {error}"))?.len();
    let sent = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&sent);
    // Bound memory independently of asset size. The next chunk is read only
    // when the HTTP transport polls the body, so socket backpressure stops
    // progress. This counts bytes handed to the transport, not TCP ACKs.
    let stream = futures::stream::try_unfold((file, counter), |(mut file, counter)| async move {
        let mut chunk = vec![0; 64 * 1024];
        let count = file.read(&mut chunk)?;
        if count == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        chunk.truncate(count);
        counter.fetch_add(count as u64, Ordering::Relaxed);
        Ok(Some((chunk, (file, counter))))
    });
    let mut builder = reqwest::Client::builder()
        // uploads.github.com large-body HTTP/2 transfers stalled in both gh
        // and curl, while the same 100 MB body completed over HTTP/1.1 in
        // 6–9s (including gh with HTTP/2 disabled). HTTP/1.1 can also get a
        // slow connection, so progress/retry policy remains necessary. Keep
        // this explicit if another member enables reqwest's HTTP/2 feature.
        .http1_only()
        .connect_timeout(request.config.connect_timeout)
        // An asset POST must not replay its bytes or credentials at a new URL.
        .redirect(reqwest::redirect::Policy::none());
    if let Some(timeout) = request.config.overall_timeout {
        builder = builder.timeout(timeout);
    }
    let client = builder.build().map_err(|error| error.without_url().to_string())?;
    let started = Instant::now();
    eprintln!(
        "upload {} started: {total} bytes; HTTP/1.1 overall={} minimum={} B/s over {:.1}s; sent counts bytes handed to HTTP transport",
        request.url,
        request
            .config
            .overall_timeout
            .map(|timeout| format!("{:.1}s", timeout.as_secs_f64()))
            .unwrap_or_else(|| "progress-only".to_owned()),
        request.config.min_bytes_per_second,
        request.config.low_speed_window.as_secs_f64(),
    );
    let send = async {
        let response = client
            .post(&request.url)
            .bearer_auth(&request.auth_token)
            .header(reqwest::header::USER_AGENT, "mono-release/0.1")
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(reqwest::header::CONTENT_LENGTH, total)
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await
            .map_err(|error| {
                let label = if error.is_timeout() {
                    "upload timed out"
                } else {
                    "upload transport failed"
                };
                format!("{label}: {:#}", anyhow::Error::new(error.without_url()))
            })?;
        let status = response.status();
        eprintln!(
            "upload {} response: status={status} protocol={:?}",
            request.url,
            response.version()
        );
        // The caller needs no response body. Receiving 201 confirms GitHub
        // accepted the upload; waiting for an unused body can itself stall.
        if status != reqwest::StatusCode::CREATED {
            return Err(format!("upload HTTP {status}"));
        }
        if sent.load(Ordering::Relaxed) != total {
            return Err("server accepted upload before the whole file was sent".to_owned());
        }
        Ok(())
    };
    let result = observe(request, &sent, total, started, send).await;
    let count = sent.load(Ordering::Relaxed);
    eprintln!(
        "upload {} {}: sent {count}/{total} bytes in {:.1}s; average {:.0} B/s{}",
        request.url,
        if result.is_ok() { "completed" } else { "failed" },
        started.elapsed().as_secs_f64(),
        count as f64 / started.elapsed().as_secs_f64().max(0.001),
        result
            .as_ref()
            .err()
            .map(|error| format!("; {error}"))
            .unwrap_or_default(),
    );
    result
}

async fn observe(
    request: &UploadRequest,
    sent: &AtomicU64,
    total: u64,
    started: Instant,
    send: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    tokio::pin!(send);
    let mut window_start = Instant::now();
    let mut window_bytes = 0;
    let mut last_bytes = 0;
    let mut last_progress = Instant::now();
    let mut awaiting_response = None;
    let mut interval = tokio::time::interval(request.config.progress_interval.min(request.config.low_speed_window));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let overall = async {
        match request.config.overall_timeout {
            Some(timeout) => tokio::time::sleep(timeout).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(overall);
    loop {
        tokio::select! {
            result = &mut send => return result,
            () = &mut overall => return Err("overall upload deadline exceeded".to_owned()),
            _ = interval.tick() => {
                let bytes = sent.load(Ordering::Relaxed);
                let elapsed = window_start.elapsed();
                let rate = (bytes - window_bytes) as f64 / elapsed.as_secs_f64().max(0.001);
                let phase = if bytes == total { "awaiting server response" } else { "sending body" };
                eprintln!(
                    "upload {} progress: sent {bytes}/{total} bytes in {:.1}s; window {rate:.0} B/s; {phase}",
                    request.url, started.elapsed().as_secs_f64(),
                );
                if bytes != last_bytes {
                    last_progress = Instant::now();
                    last_bytes = bytes;
                }
                if bytes == total {
                    let since = awaiting_response.get_or_insert_with(Instant::now);
                    if since.elapsed() >= request.config.response_timeout {
                        return Err(format!("upload stalled: awaiting server response for {:.1}s", since.elapsed().as_secs_f64()));
                    }
                } else if last_progress.elapsed() >= request.config.low_speed_window {
                    return Err(format!("upload stalled: {phase}; no progress for {:.1}s", last_progress.elapsed().as_secs_f64()));
                }
                if elapsed >= request.config.low_speed_window {
                    if bytes < total && rate < request.config.min_bytes_per_second as f64 {
                        return Err(format!("slow upload: {rate:.0} B/s over {:.1}s, below {} B/s minimum", elapsed.as_secs_f64(), request.config.min_bytes_per_second));
                    }
                    window_start = Instant::now();
                    window_bytes = bytes;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "http_upload_tests.rs"]
mod tests;
