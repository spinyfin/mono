//! Bounded streaming bodies and progress deadlines shared by HTTP uploaders.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::Instant;

/// Bounds for one connection, not a retry policy.
#[derive(Debug, Clone)]
pub struct UploadConfig {
    pub connect_timeout: Duration,
    pub overall_timeout: Option<Duration>,
    pub progress_interval: Duration,
    pub low_speed_window: Duration,
    pub min_bytes_per_second: u64,
    /// `None` enforces each window; `Some(grace)` enforces the average since
    /// the attempt started after the grace period, tolerating brief dips.
    pub average_rate_grace: Option<Duration>,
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
            average_rate_grace: None,
            // The 377.7 MB probe awaited confirmation for roughly 16s after
            // handing off its body. Leave room for slower socket drainage.
            response_timeout: Duration::from_secs(120),
        }
    }
}

impl UploadConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.progress_interval.is_zero() || self.low_speed_window.is_zero() {
            return Err("upload progress_interval and low_speed_window must be positive".into());
        }
        Ok(())
    }
}

/// Reads at most 64 KiB per transport poll, respecting socket backpressure.
/// Counts bytes handed to HTTP, not TCP acknowledgements; works for files and bytes.
pub fn body(reader: impl AsyncRead + Unpin + Send + 'static, counter: Arc<AtomicU64>) -> reqwest::Body {
    reqwest::Body::wrap_stream(futures::stream::try_unfold(
        (reader, counter),
        |(mut reader, counter)| async move {
            let mut chunk = vec![0; 64 * 1024];
            let count = reader.read(&mut chunk).await?;
            if count == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            chunk.truncate(count);
            counter.fetch_add(count as u64, Ordering::Relaxed);
            Ok(Some((chunk, (reader, counter))))
        },
    ))
}

/// Observes one request, including body stalls and waiting for its response.
/// The caller supplies a credential-free label and sanitizes transport errors.
pub async fn observe<T>(
    label: &str,
    config: &UploadConfig,
    sent: &AtomicU64,
    total: u64,
    started: Instant,
    send: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    config.validate()?;
    tokio::pin!(send);
    let mut window_start = Instant::now();
    let mut window_bytes = 0;
    let mut last_bytes = 0;
    let mut last_progress = Instant::now();
    let mut awaiting_response = None;
    let mut interval = tokio::time::interval(config.progress_interval.min(config.low_speed_window));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let overall = async {
        match config.overall_timeout {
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
                    label, started.elapsed().as_secs_f64(),
                );
                if bytes != last_bytes {
                    last_progress = Instant::now();
                    last_bytes = bytes;
                }
                if bytes == total {
                    let since = awaiting_response.get_or_insert_with(Instant::now);
                    if since.elapsed() >= config.response_timeout {
                        return Err(format!("upload stalled: awaiting server response for {:.1}s", since.elapsed().as_secs_f64()));
                    }
                } else if last_progress.elapsed() >= config.low_speed_window {
                    return Err(format!("upload stalled: {phase}; no progress for {:.1}s", last_progress.elapsed().as_secs_f64()));
                }
                let window_full = elapsed >= config.low_speed_window;
                let (measured, span, due) = match config.average_rate_grace {
                    Some(grace) => {
                        let span = started.elapsed();
                        (bytes as f64 / span.as_secs_f64().max(0.001), span, span >= grace)
                    }
                    None => (rate, elapsed, window_full),
                };
                if due && bytes < total && measured < config.min_bytes_per_second as f64 {
                    return Err(format!("slow upload: {measured:.0} B/s over {:.1}s, below {} B/s minimum", span.as_secs_f64(), config.min_bytes_per_second));
                }
                if window_full {
                    window_start = Instant::now();
                    window_bytes = bytes;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
