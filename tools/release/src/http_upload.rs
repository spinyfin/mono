//! Streaming upload of a release asset, with observable and bounded progress.
//! Retries belong to release_api: every new POST must first remove any asset
//! left by the previous attempt, including GitHub's empty `starter` assets.

pub use http_upload::UploadConfig;
use http_upload::observe;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::time::Instant;

use crate::http_runtime::{ensure_rustls_provider, tokio_runtime};

/// Authentication is deliberately excluded from Debug and progress output.
pub struct UploadRequest {
    pub url: String,
    pub source: PathBuf,
    pub auth_token: String,
    pub config: UploadConfig,
}

/// Runs exactly one POST. A fresh file and connection are used for each call.
pub fn upload_once(request: &UploadRequest) -> Result<(), String> {
    request.config.validate()?;
    tokio_runtime().block_on(transfer(request))
}

async fn transfer(request: &UploadRequest) -> Result<(), String> {
    ensure_rustls_provider();
    let file = tokio::fs::File::open(&request.source)
        .await
        .map_err(|error| format!("open upload: {error}"))?;
    let total = file
        .metadata()
        .await
        .map_err(|error| format!("stat upload: {error}"))?
        .len();
    let sent = Arc::new(AtomicU64::new(0));
    let body = http_upload::body(file, Arc::clone(&sent));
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
        "upload {} started: {total} bytes; HTTP/1.1 overall={} minimum={} B/s {}; sent counts bytes handed to HTTP transport",
        request.url,
        request
            .config
            .overall_timeout
            .map(|timeout| format!("{:.1}s", timeout.as_secs_f64()))
            .unwrap_or_else(|| "progress-only".to_owned()),
        request.config.min_bytes_per_second,
        request
            .config
            .average_rate_grace
            .map(|grace| format!("on average after {:.1}s", grace.as_secs_f64()))
            .unwrap_or_else(|| format!("over {:.1}s", request.config.low_speed_window.as_secs_f64())),
    );
    let send = async {
        let response = client
            .post(&request.url)
            .bearer_auth(&request.auth_token)
            .header(reqwest::header::USER_AGENT, "mono-release/0.1")
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(reqwest::header::CONTENT_LENGTH, total)
            .body(body)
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
    let result = observe(&request.url, &request.config, &sent, total, started, send).await;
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

#[cfg(test)]
#[path = "http_upload_tests.rs"]
mod tests;
