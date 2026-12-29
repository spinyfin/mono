//! Shared HTTP retry loop, exponential backoff, `Retry-After` parsing, and
//! process-wide `rustls` crypto provider initialization.
//!
//! Used by `boss-http-retry`, `boss-github`, `checkleft`,
//! `spinyfin-github-app-auth`, and `release` so the retry loop (backed by
//! [`backon`]), `Retry-After` parsing, and `rustls` `OnceLock` setup live in
//! one place. Backoff and jitter math live in `spinyfin_backoff` and are
//! re-exported here.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Result, bail};
use backon::{ExponentialBuilder, Retryable};
use reqwest::StatusCode;
pub use spinyfin_backoff::{exponential_delay, jitter_at};
use tracing::info;

/// Install the process-wide `rustls` ring crypto provider exactly once.
///
/// The workspace pins `reqwest` to `rustls-no-provider`, so a default crypto
/// provider must be installed before the first TLS handshake or
/// `Client::build` panics. `install_default` errors if one is already set —
/// ignoring that makes repeated calls safe.
pub fn ensure_rustls_provider() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Process-wide `reqwest::Client` with no default timeout and redirects
/// disabled.
///
/// Callers apply their own per-request timeout so one pooled client serves
/// callers with very different budgets. Redirects are disabled so auth headers
/// are never forwarded to another host and 3xx responses surface explicitly.
pub fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        ensure_rustls_provider();
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest::Client::build should not fail with default config")
    })
}

/// How many attempts to make and how long to back off between them. Backoff
/// is exponential (`base_backoff * 2^(attempt-1)`), capped at `max_backoff`.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Total attempts, `>= 1`. `1` means no retry.
    pub max_attempts: u32,
    /// Backoff before the first retry; doubles for each subsequent retry.
    pub base_backoff: Duration,
    /// Upper bound on any single backoff.
    pub max_backoff: Duration,
}

impl RetryPolicy {
    /// One attempt, no retry.
    pub const NONE: RetryPolicy = RetryPolicy {
        max_attempts: 1,
        base_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
    };

    pub const fn new(max_attempts: u32, base_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            max_attempts,
            base_backoff,
            max_backoff,
        }
    }
}

/// Backoff before the `attempt + 1`th try (1-based `attempt`), exponential
/// and capped at `policy.max_backoff`. Not jittered — callers that want jitter
/// apply [`jitter`] on top.
pub fn backoff_delay(policy: &RetryPolicy, attempt: u32) -> Duration {
    exponential_delay(policy.base_backoff, policy.max_backoff, attempt.saturating_sub(1))
}

/// Jitter `delay` by +/-25%. A zero delay is never jittered into a nonzero
/// wait, so [`RetryPolicy::NONE`] stays instant.
pub fn jitter(delay: Duration) -> Duration {
    spinyfin_backoff::jitter(delay, 0.75, 1.25)
}

/// Retry policy for [`get_bytes_with_retry`].
pub struct GetRetryPolicy<'a> {
    pub max_attempts: u32,
    /// Delay before the second attempt; doubles on each later attempt.
    pub base_delay: Duration,
    /// Cap on one backoff sleep, including a server-supplied `Retry-After`.
    /// Production callers use [`GET_MAX_RETRY_DELAY`].
    pub max_delay: Duration,
    /// When set, a 404 is treated as transient (e.g. a just-published file)
    /// and retried with this base delay. When unset, a 404 fails at once.
    pub not_found_base_delay: Option<Duration>,
    /// When set, returns the time left in an overall budget. Each request is
    /// bounded by it, and no retry is started that would outlast it.
    pub remaining: Option<&'a dyn Fn() -> Duration>,
}

/// Cap on one backoff sleep for the generic GET, including a server-supplied
/// `Retry-After`, so a hostile or misconfigured server cannot stall a fetch
/// for hours when no overall budget is set.
pub const GET_MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Settings for [`retry_loop`] and [`retry_loop_detailed`].
pub struct RetrySettings<'a> {
    pub max_attempts: u32,
    pub base_delay: Duration,
    /// Cap on a single backoff sleep, including a server-supplied `Retry-After`.
    pub max_delay: Duration,
    pub jitter: bool,
    pub not_found_base_delay: Option<Duration>,
    pub remaining: Option<&'a dyn Fn() -> Duration>,
    /// Per-attempt request timeout, further clamped by [`Self::remaining`].
    pub request_timeout: Option<Duration>,
}

impl<'a> RetrySettings<'a> {
    pub fn from_get(policy: &'a GetRetryPolicy<'a>) -> Self {
        Self {
            max_attempts: policy.max_attempts,
            base_delay: policy.base_delay,
            max_delay: policy.max_delay,
            jitter: false,
            not_found_base_delay: policy.not_found_base_delay,
            remaining: policy.remaining,
            request_timeout: None,
        }
    }
}

pub fn is_retryable_http_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Classified failure of one HTTP attempt, before the retry loop fills in the
/// attempt count.
#[derive(Debug)]
pub struct AttemptFailure {
    pub kind: FailureKind,
    pub retryable: bool,
    pub retry_after: Option<Duration>,
    pub cause: String,
}

#[derive(Debug)]
pub enum FailureKind {
    Timeout,
    Transport(reqwest::Error),
    Body(reqwest::Error),
    Http { status: StatusCode, body: Vec<u8> },
}

impl AttemptFailure {
    fn timed_out(&self) -> bool {
        matches!(self.kind, FailureKind::Timeout)
    }

    fn not_found(&self) -> bool {
        matches!(self.kind, FailureKind::Http { status, .. } if status == StatusCode::NOT_FOUND)
    }
}

/// Final classified result after retries have been applied.
#[derive(Debug)]
pub enum SendOutcome {
    Success(Vec<u8>),
    Timeout {
        attempts: u32,
    },
    Transport {
        error: reqwest::Error,
        attempts: u32,
    },
    Body {
        error: reqwest::Error,
        attempts: u32,
    },
    Http {
        status: StatusCode,
        body: Vec<u8>,
        attempts: u32,
    },
}

pub struct RetryNotice<'a> {
    pub attempt: u32,
    pub max_attempts: u32,
    pub cause: &'a str,
    pub delay: Duration,
}

pub fn failure_from_send(error: reqwest::Error) -> AttemptFailure {
    if error.is_timeout() {
        return AttemptFailure {
            kind: FailureKind::Timeout,
            retryable: true,
            retry_after: None,
            cause: "timed out".to_owned(),
        };
    }
    // Resets and early closes on pooled connections are not `is_connect()`
    // but are transient; only clearly permanent request errors are terminal.
    let retryable = !(error.is_builder() || error.is_redirect());
    AttemptFailure {
        cause: format!("transport error: {error}"),
        kind: FailureKind::Transport(error),
        retryable,
        retry_after: None,
    }
}

pub fn failure_from_body(error: reqwest::Error) -> AttemptFailure {
    if error.is_timeout() {
        return AttemptFailure {
            kind: FailureKind::Timeout,
            retryable: true,
            retry_after: None,
            cause: "timed out reading the response body".to_owned(),
        };
    }
    let retryable = error.is_body() || error.is_connect();
    AttemptFailure {
        cause: format!("response body error: {error}"),
        kind: FailureKind::Body(error),
        retryable,
        retry_after: None,
    }
}

pub fn failure_from_http(
    status: StatusCode,
    body: Vec<u8>,
    retry_after: Option<Duration>,
    retry_not_found: bool,
) -> AttemptFailure {
    let retryable = is_retryable_http_status(status) || (status == StatusCode::NOT_FOUND && retry_not_found);
    let retry_after = retry_after.filter(|_| is_retryable_http_status(status));
    AttemptFailure {
        cause: format!("HTTP {status}"),
        kind: FailureKind::Http { status, body },
        retryable,
        retry_after,
    }
}

/// Integer-seconds or HTTP-date `Retry-After` (IMF-fixdate, plus the obsolete
/// RFC 850 and asctime forms RFC 9110 requires recipients to accept). A past
/// HTTP-date is a zero delay (retry immediately). An unparseable value is
/// ignored.
pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let when = httpdate::parse_http_date(value).ok()?;
    Some(when.duration_since(SystemTime::now()).unwrap_or(Duration::ZERO))
}

pub fn retry_delay(settings: &RetrySettings<'_>, attempt: u32, failure: &AttemptFailure) -> Duration {
    compute_delay(settings, attempt, failure.retry_after, failure.not_found())
}

fn compute_delay(
    settings: &RetrySettings<'_>,
    attempt: u32,
    retry_after: Option<Duration>,
    not_found: bool,
) -> Duration {
    if let Some(retry_after) = retry_after {
        return retry_after.min(settings.max_delay);
    }
    let base = if not_found {
        settings.not_found_base_delay.unwrap_or(settings.base_delay)
    } else {
        settings.base_delay
    };
    let capped = exponential_delay(base, settings.max_delay, attempt.saturating_sub(1));
    if settings.jitter { jitter(capped) } else { capped }
}

struct AttemptMeta {
    retryable: bool,
    retry_after: Option<Duration>,
    not_found: bool,
    cause: String,
    budget_stopped: bool,
}

/// Run `attempt_fn` (1-based attempt index) up to `max_attempts` using
/// [`backon::ExponentialBuilder`] for loop control, letting typed callers
/// supply their own retry predicate, delay schedule, and retry callback.
///
/// The returned future is `Send` when the caller's closures and attempt future
/// are `Send`.
pub async fn retry_typed<T, E, F, Fut>(
    max_attempts: u32,
    mut attempt_fn: F,
    mut should_retry: impl FnMut(&E) -> bool,
    mut delay_for: impl FnMut(&E, u32) -> Duration,
    mut on_retry: impl FnMut(u32, u32, &E, Duration),
) -> std::result::Result<T, E>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = std::result::Result<T, E>>,
{
    let max_attempts = max_attempts.max(1);
    let backoff = ExponentialBuilder::new()
        .with_min_delay(Duration::from_millis(1))
        .with_max_delay(Duration::from_secs(60))
        .with_max_times(max_attempts.saturating_sub(1) as usize);

    let attempts = AtomicU32::new(0);

    (|| {
        let attempt = attempts.fetch_add(1, Ordering::Relaxed) + 1;
        attempt_fn(attempt)
    })
    .retry(backoff)
    .when(|err: &E| should_retry(err))
    .adjust(|err: &E, candidate: Option<Duration>| {
        let _ = candidate?;
        Some(delay_for(err, attempts.load(Ordering::Relaxed)))
    })
    .notify(|err: &E, delay: Duration| {
        on_retry(attempts.load(Ordering::Relaxed), max_attempts, err, delay);
    })
    .sleep(|delay: Duration| async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    })
    .await
}

/// Run `send_once` up to `max_attempts`, honouring budget, `Retry-After`, and
/// jittered exponential backoff via [`backon::ExponentialBuilder`]. If no
/// attempt succeeded and at least one timed out, the outcome is
/// [`SendOutcome::Timeout`] even when a later attempt failed for a different
/// retryable reason.
pub async fn retry_loop<F, Fut>(
    settings: &RetrySettings<'_>,
    send_once: F,
    on_retry: impl FnMut(RetryNotice<'_>),
) -> SendOutcome
where
    F: FnMut(u32, Duration) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, AttemptFailure>>,
{
    retry_loop_detailed(settings, send_once, on_retry).await.0
}

/// Like [`retry_loop`], also reporting whether the loop stopped early because
/// the overall budget ran out (rather than a non-retryable failure or the
/// attempt limit).
pub async fn retry_loop_detailed<F, Fut>(
    settings: &RetrySettings<'_>,
    send_once: F,
    mut on_retry: impl FnMut(RetryNotice<'_>),
) -> (SendOutcome, bool)
where
    F: FnMut(u32, Duration) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, AttemptFailure>>,
{
    let max_attempts = settings.max_attempts.max(1);
    let backoff = ExponentialBuilder::new()
        .with_min_delay(settings.base_delay)
        .with_max_delay(settings.max_delay)
        .with_max_times(max_attempts.saturating_sub(1) as usize);

    let send_once = RefCell::new(send_once);
    let last = RefCell::new(None::<AttemptFailure>);
    let attempts = Cell::new(0u32);
    let saw_timeout = Cell::new(false);
    let budget_stopped = Cell::new(false);

    let result = (|| {
        let send_once = &send_once;
        let last = &last;
        let attempts = &attempts;
        let saw_timeout = &saw_timeout;
        async move {
            let next_attempt = attempts.get() + 1;
            if remaining_budget(settings).is_some_and(|remaining| remaining.is_zero() && next_attempt > 1) {
                return Err(AttemptMeta {
                    retryable: false,
                    retry_after: None,
                    not_found: false,
                    cause: String::new(),
                    budget_stopped: true,
                });
            }
            attempts.set(next_attempt);
            let timeout = attempt_timeout(settings);
            let fut = (send_once.borrow_mut())(next_attempt, timeout);
            match fut.await {
                Ok(bytes) => Ok(bytes),
                Err(failure) => {
                    if failure.timed_out() {
                        saw_timeout.set(true);
                    }
                    let meta = AttemptMeta {
                        retryable: failure.retryable,
                        retry_after: failure.retry_after,
                        not_found: failure.not_found(),
                        cause: failure.cause.clone(),
                        budget_stopped: false,
                    };
                    *last.borrow_mut() = Some(failure);
                    Err(meta)
                }
            }
        }
    })
    .retry(backoff)
    .when(|meta: &AttemptMeta| meta.retryable)
    .adjust(|meta: &AttemptMeta, candidate: Option<Duration>| {
        // Use `backon` for attempt counting and loop control, but compute the
        // wait via exact integer doubling to avoid `f32` drift (e.g.
        // 200.000003ms for 100ms * 2).
        let _ = candidate?;
        let delay = compute_delay(settings, attempts.get(), meta.retry_after, meta.not_found);
        if remaining_budget(settings).is_some_and(|remaining| remaining <= delay) {
            budget_stopped.set(true);
            return None;
        }
        Some(delay)
    })
    .notify(|meta: &AttemptMeta, delay: Duration| {
        on_retry(RetryNotice {
            attempt: attempts.get(),
            max_attempts,
            cause: &meta.cause,
            delay,
        });
    })
    .sleep(|delay: Duration| async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    })
    .await;

    match result {
        Ok(bytes) => (SendOutcome::Success(bytes), false),
        Err(meta) => {
            let stopped = budget_stopped.get() || meta.budget_stopped;
            (finish(last.into_inner(), attempts.get(), saw_timeout.get()), stopped)
        }
    }
}

fn remaining_budget(settings: &RetrySettings<'_>) -> Option<Duration> {
    settings.remaining.map(|remaining| remaining())
}

fn attempt_timeout(settings: &RetrySettings<'_>) -> Duration {
    let remaining = remaining_budget(settings);
    match (settings.request_timeout, remaining) {
        (Some(timeout), Some(remaining)) => timeout.min(remaining).max(Duration::from_millis(1)),
        (Some(timeout), None) => timeout.max(Duration::from_millis(1)),
        (None, Some(remaining)) => remaining.max(Duration::from_millis(1)),
        (None, None) => Duration::from_secs(u64::MAX / 4),
    }
}

fn finish(last: Option<AttemptFailure>, attempts: u32, saw_timeout: bool) -> SendOutcome {
    let attempts = attempts.max(1);
    if saw_timeout && last.as_ref().is_none_or(|failure| failure.retryable) {
        return SendOutcome::Timeout { attempts };
    }
    match last {
        None
        | Some(AttemptFailure {
            kind: FailureKind::Timeout,
            ..
        }) => SendOutcome::Timeout { attempts },
        Some(AttemptFailure {
            kind: FailureKind::Transport(error),
            ..
        }) => SendOutcome::Transport { error, attempts },
        Some(AttemptFailure {
            kind: FailureKind::Body(error),
            ..
        }) => SendOutcome::Body { error, attempts },
        Some(AttemptFailure {
            kind: FailureKind::Http { status, body },
            ..
        }) => SendOutcome::Http { status, body, attempts },
    }
}

/// GETs `url`, retrying transient failures (connect/timeout/body errors, 429
/// and 5xx, and 404 when the policy says so). `what` names the resource in
/// error messages.
pub async fn get_bytes_with_retry(
    client: &reqwest::Client,
    url: &reqwest::Url,
    what: &str,
    policy: &GetRetryPolicy<'_>,
) -> Result<Vec<u8>> {
    let settings = RetrySettings::from_get(policy);
    let retry_not_found = policy.not_found_base_delay.is_some();
    let (outcome, budget_stopped) = retry_loop_detailed(
        &settings,
        |attempt, timeout| {
            let mut request = client.get(url.clone());
            if policy.remaining.is_some() || settings.request_timeout.is_some() {
                request = request.timeout(timeout);
            }
            async move {
                info!(url = %url, attempt, max_attempts = policy.max_attempts, "fetching {what}");
                send_attempt_inner(request, false, retry_not_found.then_some(what)).await
            }
        },
        |_| {},
    )
    .await;
    match outcome {
        SendOutcome::Success(bytes) => Ok(bytes),
        SendOutcome::Timeout { attempts } => Err(get_retry_error(
            format!("failed to retrieve {what}: timed out"),
            attempts,
            policy.max_attempts,
            budget_stopped,
        )),
        SendOutcome::Transport { error, attempts } => Err(get_retry_error(
            format!("failed to retrieve {what}: {error}"),
            attempts,
            policy.max_attempts,
            budget_stopped,
        )),
        SendOutcome::Body { error, attempts } => Err(get_retry_error(
            format!("failed to read {what} response body: {error}"),
            attempts,
            policy.max_attempts,
            budget_stopped,
        )),
        SendOutcome::Http { status, attempts, .. } => {
            let message = format!("{what} returned {status}");
            if !is_retryable_http_status(status)
                && !(status == StatusCode::NOT_FOUND && policy.not_found_base_delay.is_some())
            {
                bail!("{message}");
            }
            Err(get_retry_error(message, attempts, policy.max_attempts, budget_stopped))
        }
    }
}

fn get_retry_error(message: String, attempts: u32, max_attempts: u32, deadline_exhausted: bool) -> anyhow::Error {
    if deadline_exhausted {
        anyhow::anyhow!("{message} after {attempts} of {max_attempts} attempts (deadline exhausted)")
    } else {
        anyhow::anyhow!("{message} after {attempts} attempts")
    }
}

async fn send_attempt_inner(
    request: reqwest::RequestBuilder,
    accepted_write_body_is_final: bool,
    not_found_what: Option<&str>,
) -> Result<Vec<u8>, AttemptFailure> {
    let retry_not_found = not_found_what.is_some();
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => return Err(failure_from_send(error)),
    };
    let retry_after = parse_retry_after(response.headers());
    let status = response.status();
    if status == StatusCode::NOT_FOUND
        && let Some(what) = not_found_what
    {
        let _ = response.bytes().await;
        let mut failure = failure_from_http(status, Vec::new(), retry_after, true);
        failure.cause = format!("{what} returned 404 Not Found");
        return Err(failure);
    }
    if !status.is_success() {
        let body = response.bytes().await.unwrap_or_default().to_vec();
        return Err(failure_from_http(status, body, retry_after, retry_not_found));
    }
    match response.bytes().await {
        Ok(bytes) => Ok(bytes.to_vec()),
        Err(error) if accepted_write_body_is_final => Err(AttemptFailure {
            cause: format!("response body error after accepted write: {error}"),
            kind: FailureKind::Body(error),
            retryable: false,
            retry_after: None,
        }),
        Err(error) => Err(failure_from_body(error)),
    }
}

/// Send one HTTP request and classify transport, status, `Retry-After`, and
/// body-read outcomes. When `accepted_write_body_is_final` is `true`, a body
/// read failure after a 2xx response is marked non-retryable so a write that
/// the server already accepted is not replayed.
pub async fn send_attempt(
    request: reqwest::RequestBuilder,
    accepted_write_body_is_final: bool,
) -> Result<Vec<u8>, AttemptFailure> {
    send_attempt_inner(request, accepted_write_body_is_final, None).await
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::{Duration, Instant, UNIX_EPOCH};

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn url(server: &MockServer) -> reqwest::Url {
        format!("{}/file", server.uri()).parse().expect("url")
    }

    fn policy<'a>(not_found_base_delay: Option<Duration>) -> GetRetryPolicy<'a> {
        GetRetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(5),
            max_delay: GET_MAX_RETRY_DELAY,
            not_found_base_delay,
            remaining: None,
        }
    }

    fn client() -> reqwest::Client {
        ensure_rustls_provider();
        reqwest::Client::new()
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        let policy = RetryPolicy::new(6, Duration::from_millis(100), Duration::from_millis(1000));
        assert_eq!(backoff_delay(&policy, 1), Duration::from_millis(100));
        assert_eq!(backoff_delay(&policy, 2), Duration::from_millis(200));
        assert_eq!(backoff_delay(&policy, 3), Duration::from_millis(400));
        assert_eq!(backoff_delay(&policy, 5), Duration::from_millis(1000));
        assert_eq!(
            exponential_delay(Duration::from_millis(100), Duration::from_millis(1000), 500),
            Duration::from_millis(1000)
        );
    }

    #[test]
    fn jitter_stays_within_plus_minus_25_percent() {
        assert_eq!(jitter(Duration::ZERO), Duration::ZERO);
        let base = Duration::from_millis(100);
        for _ in 0..100 {
            let jittered = jitter(base);
            assert!(
                jittered >= Duration::from_millis(75) && jittered <= Duration::from_millis(125),
                "{jittered:?}"
            );
        }
    }

    #[tokio::test]
    async fn retry_typed_future_is_send() {
        fn assert_send<F: Future + Send>(f: F) -> F {
            f
        }
        let result = assert_send(retry_typed(
            2,
            |attempt| async move { if attempt == 1 { Err("transient") } else { Ok(42) } },
            |err| *err == "transient",
            |_err, _attempt| Duration::ZERO,
            |_attempt, _max, _err, _delay| {},
        ))
        .await;
        assert_eq!(result, Ok(42));
    }

    #[test]
    fn http_client_returns_the_same_singleton() {
        let a = http_client() as *const reqwest::Client;
        let b = http_client() as *const reqwest::Client;
        assert_eq!(a, b);
    }

    #[test]
    fn parse_http_date_known_instant() {
        let parsed = httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").expect("date");
        assert_eq!(
            parsed.duration_since(UNIX_EPOCH).expect("epoch").as_secs(),
            1_445_412_480
        );
    }

    #[test]
    fn parse_retry_after_reads_integer_seconds_and_http_dates() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "7".parse().expect("header"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(7)));

        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().expect("header"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));

        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2099 07:28:00 GMT".parse().expect("header"),
        );
        let delay = parse_retry_after(&headers).expect("future date");
        assert!(
            delay > Duration::from_secs(60),
            "future HTTP-date should be far away, got {delay:?}"
        );

        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Sunday, 06-Nov-94 08:49:37 GMT".parse().expect("header"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));

        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Sun Nov  6 08:49:37 1994".parse().expect("header"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
    }

    #[test]
    fn retry_after_above_cap_is_clamped() {
        let settings = RetrySettings {
            max_attempts: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(8),
            jitter: false,
            not_found_base_delay: None,
            remaining: None,
            request_timeout: None,
        };
        let failure = AttemptFailure {
            kind: FailureKind::Http {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: Vec::new(),
            },
            retryable: true,
            retry_after: Some(Duration::from_secs(3600)),
            cause: "HTTP 503".to_owned(),
        };
        assert_eq!(retry_delay(&settings, 1, &failure), Duration::from_secs(8));
    }

    #[tokio::test]
    async fn budget_exhausted_at_loop_top_does_not_count_unsent_attempt() {
        // `remaining` is consulted three times on a successful first iteration
        // (top-of-loop check, per-attempt timeout, delay check) and then at
        // the top of the next iteration. Return a positive budget for those
        // first three calls so the first request is sent, then zero so the
        // second iteration stops before `send_once`.
        let remaining_calls = Cell::new(0);
        let remaining = || {
            let n = remaining_calls.get();
            remaining_calls.set(n + 1);
            if n < 3 {
                Duration::from_millis(50)
            } else {
                Duration::ZERO
            }
        };
        let settings = RetrySettings {
            max_attempts: 4,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
            jitter: false,
            not_found_base_delay: None,
            remaining: Some(&remaining),
            request_timeout: Some(Duration::from_millis(10)),
        };
        let sends = Cell::new(0);
        let (outcome, budget_stopped) = retry_loop_detailed(
            &settings,
            |_attempt, _timeout| {
                sends.set(sends.get() + 1);
                async {
                    Err(AttemptFailure {
                        kind: FailureKind::Timeout,
                        retryable: true,
                        retry_after: Some(Duration::ZERO),
                        cause: "timed out".to_owned(),
                    })
                }
            },
            |_| {},
        )
        .await;
        assert!(
            budget_stopped,
            "loop must stop because remaining hit zero at the next iteration"
        );
        assert_eq!(sends.get(), 1, "only the first request is sent");
        match outcome {
            SendOutcome::Timeout { attempts } => {
                assert_eq!(
                    attempts,
                    sends.get(),
                    "reported attempts must equal send_once invocations, not the unsent next slot"
                );
            }
            other => panic!("expected timeout after the sent attempts, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn timeout_then_retryable_http_reports_timeout_after_all_attempts() {
        let n = Cell::new(0);
        let settings = RetrySettings {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(5),
            jitter: false,
            not_found_base_delay: None,
            remaining: None,
            request_timeout: Some(Duration::from_secs(1)),
        };
        let outcome = retry_loop(
            &settings,
            |_attempt, _timeout| {
                n.set(n.get() + 1);
                let kind = n.get();
                async move {
                    if kind == 1 {
                        Err(AttemptFailure {
                            kind: FailureKind::Timeout,
                            retryable: true,
                            retry_after: None,
                            cause: "timed out".to_owned(),
                        })
                    } else {
                        Err(failure_from_http(StatusCode::BAD_GATEWAY, Vec::new(), None, false))
                    }
                }
            },
            |_| {},
        )
        .await;
        assert!(
            matches!(outcome, SendOutcome::Timeout { attempts: 3 }),
            "mixed timeout then 502 must stay a timeout, got {outcome:?}"
        );
        assert_eq!(n.get(), 3);
    }

    #[tokio::test]
    async fn not_found_fails_at_once_without_not_found_delay() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/file"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let error = get_bytes_with_retry(&client(), &url(&server), "thing", &policy(None))
            .await
            .expect_err("404 should fail");
        assert!(error.to_string().contains("404"), "{error}");
    }

    #[tokio::test]
    async fn remaining_budget_cuts_retries_short() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/file"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;

        let remaining = || Duration::from_secs(5);
        let policy = GetRetryPolicy {
            base_delay: Duration::from_secs(60),
            remaining: Some(&remaining),
            ..policy(None)
        };
        let error = get_bytes_with_retry(&client(), &url(&server), "thing", &policy)
            .await
            .expect_err("503 should fail");
        let message = error.to_string();
        assert!(message.contains("503"), "{message}");
        assert!(
            message.contains("after 1 of 3 attempts (deadline exhausted)"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn retries_transient_failure_then_returns_body() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/file"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/file"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"payload".to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        let bytes = get_bytes_with_retry(&client(), &url(&server), "thing", &policy(None))
            .await
            .expect("should succeed");
        assert_eq!(bytes, b"payload");
    }

    #[test]
    fn generic_get_caps_retry_after_without_budget() {
        let policy = policy(None);
        let settings = RetrySettings::from_get(&policy);
        let failure = failure_from_http(
            StatusCode::SERVICE_UNAVAILABLE,
            Vec::new(),
            Some(Duration::from_secs(3600)),
            false,
        );
        assert_eq!(retry_delay(&settings, 1, &failure), GET_MAX_RETRY_DELAY);
    }

    #[tokio::test]
    async fn closed_connection_without_response_is_retried() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let mut accepted = 0;
            loop {
                let (mut socket, _) = listener.accept().expect("accept");
                accepted += 1;
                if accepted == 1 {
                    drop(socket);
                    continue;
                }
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf);
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .expect("write");
                return accepted;
            }
        });
        let url: reqwest::Url = format!("http://{addr}/file").parse().expect("url");
        let bytes = get_bytes_with_retry(&client(), &url, "thing", &policy(None))
            .await
            .expect("reset connection should be retried");
        assert_eq!(bytes, b"ok");
        assert_eq!(server.join().expect("server"), 2);
    }

    #[tokio::test]
    async fn budgetless_get_retries_after_capped_retry_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/file"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "3600"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/file"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"payload".to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        let policy = GetRetryPolicy {
            max_delay: Duration::from_millis(40),
            remaining: None,
            ..policy(None)
        };
        let started = Instant::now();
        let bytes = get_bytes_with_retry(&client(), &url(&server), "thing", &policy)
            .await
            .expect("capped Retry-After should retry");
        let elapsed = started.elapsed();
        assert_eq!(bytes, b"payload");
        assert!(
            elapsed >= Duration::from_millis(25),
            "budgetless GET must sleep the capped Retry-After, elapsed={elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "3600s Retry-After must be capped, elapsed={elapsed:?}"
        );
    }

    #[tokio::test]
    async fn non_retryable_attempt_does_not_set_budget_stopped() {
        let remaining = || Duration::from_secs(60);
        let settings = RetrySettings {
            max_attempts: 3,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
            jitter: false,
            not_found_base_delay: None,
            remaining: Some(&remaining),
            request_timeout: None,
        };
        let mut attempts = 0;
        let (outcome, budget_stopped) = retry_loop_detailed(
            &settings,
            |_attempt, _timeout| {
                attempts += 1;
                async {
                    Err(AttemptFailure {
                        kind: FailureKind::Http {
                            status: StatusCode::BAD_REQUEST,
                            body: Vec::new(),
                        },
                        retryable: false,
                        retry_after: None,
                        cause: "HTTP 400".to_owned(),
                    })
                }
            },
            |_| {},
        )
        .await;
        assert_eq!(attempts, 1);
        assert!(
            !budget_stopped,
            "a non-retryable failure with budget remaining must not be budget-stopped"
        );
        match outcome {
            SendOutcome::Http {
                status, attempts: 1, ..
            } => {
                assert_eq!(status, StatusCode::BAD_REQUEST);
            }
            other => panic!("expected HTTP 400 after one attempt, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn non_retryable_error_under_budget_is_not_labelled_deadline() {
        let remaining = || Duration::from_secs(60);
        let url: reqwest::Url = "ftp://127.0.0.1/file".parse().expect("url");
        let policy = GetRetryPolicy {
            remaining: Some(&remaining),
            ..policy(None)
        };
        let error = get_bytes_with_retry(&client(), &url, "thing", &policy)
            .await
            .expect_err("unsupported scheme should fail without retry");
        let message = error.to_string();
        assert!(
            !message.contains("deadline exhausted"),
            "non-retryable send error with budget remaining must not be labelled deadline exhausted: {message}"
        );
        assert!(message.contains("after 1 attempts"), "{message}");
    }

    #[tokio::test]
    async fn http_503_honours_retry_after_within_cap() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/file"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "3600"))
            .expect(1)
            .mount(&server)
            .await;

        let remaining = || Duration::from_millis(80);
        let policy = GetRetryPolicy {
            base_delay: Duration::from_millis(5),
            remaining: Some(&remaining),
            ..policy(None)
        };
        let started = Instant::now();
        let error = get_bytes_with_retry(&client(), &url(&server), "thing", &policy)
            .await
            .expect_err("budget should cut the 3600s Retry-After");
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(error.to_string().contains("503"), "{error}");
    }
}
