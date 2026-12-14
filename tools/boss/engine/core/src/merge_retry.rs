//! GitHub's deadlines supplement the standing request's bounded retry policy.
use std::sync::atomic::{AtomicBool, Ordering};

use super::MergeNotAnswered;
use crate::work::WorkDb;
use anyhow::Result;
use boss_engine_gh_invocation::gh_output;
use boss_gh_telemetry::{callers, scope as gh_scope};

static MERGE_TRANSIENT_RETRY_ENABLED: AtomicBool = AtomicBool::new(true);

#[cfg(test)]
tokio::task_local! {
    static TEST_MERGE_TRANSIENT_RETRY_OVERRIDE: bool;
}

/// Turn bounded retries for temporary GitHub merge failures on or off.
pub fn set_merge_transient_retry_enabled(enabled: bool) {
    let was = MERGE_TRANSIENT_RETRY_ENABLED.swap(enabled, Ordering::Relaxed);
    if was != enabled {
        tracing::info!(enabled, "merge transient retry toggled");
    }
}

/// Whether temporary GitHub merge failures schedule bounded retries and
/// consult GitHub's `rate_limit` endpoint for reset deadlines.
pub fn merge_transient_retry_enabled() -> bool {
    #[cfg(test)]
    if let Ok(override_val) = TEST_MERGE_TRANSIENT_RETRY_OVERRIDE.try_with(|v| *v) {
        return override_val;
    }
    MERGE_TRANSIENT_RETRY_ENABLED.load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) async fn with_merge_transient_retry_enabled<F: std::future::Future>(enabled: bool, f: F) -> F::Output {
    TEST_MERGE_TRANSIENT_RETRY_OVERRIDE.scope(enabled, f).await
}

/// Schedule through the existing poller. Each attempt uses the normal executor
/// and gh_output budget accounting; there is no unmetered retry loop.
pub fn schedule_merge_retry(db: &WorkDb, intent_id: &str, error: &MergeNotAnswered, now: i64) -> Result<bool> {
    schedule_merge_retry_not_before(db, intent_id, error, now, now)
}

/// Like [`schedule_merge_retry`], clamping the scheduled retry to be no earlier
/// than `min_not_before` (for example an active engine-wide rate-limit cooldown
/// end) so persisted retry timestamps agree with the cooldown gate.
pub fn schedule_merge_retry_not_before(
    db: &WorkDb,
    intent_id: &str,
    error: &MergeNotAnswered,
    now: i64,
    min_not_before: i64,
) -> Result<bool> {
    if !merge_transient_retry_enabled() {
        return Ok(false);
    }
    let not_before = merge_retry_not_before(error, now).max(min_not_before);
    db.schedule_github_merge_retry(intent_id, now, not_before, error.retry_reason())
}

/// Earliest time this error may be retried, using deadlines annotated into
/// the diagnostic (`retry-after:` / `x-ratelimit-reset:`).
pub fn merge_retry_not_before(error: &MergeNotAnswered, now: i64) -> i64 {
    server_deadline(&error.to_string().to_ascii_lowercase(), now)
}

fn is_secondary_limit(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    text.contains("secondary") || text.contains("abuse")
}

impl MergeNotAnswered {
    pub fn retry_reason(&self) -> &'static str {
        if boss_github::availability::is_rate_limit_failure(&self.to_string()) {
            "GitHub rate limit"
        } else {
            "GitHub temporarily unavailable"
        }
    }

    /// Plain-language card/toast sentence when a retry is not being scheduled.
    pub fn card_message(&self) -> String {
        if boss_github::availability::is_rate_limit_failure(&self.to_string()) {
            "GitHub is rate-limiting this merge; try again shortly.".to_owned()
        } else {
            "GitHub is temporarily unavailable; try merging again shortly.".to_owned()
        }
    }
}

/// When GitHub is throttling, ask the free `rate_limit` endpoint for the
/// current window reset and fold it into the diagnostic so [`server_deadline`]
/// can honour it. Porcelain `gh` stderr does not include those headers.
pub(super) async fn annotate_rate_limit_deadline(message: String) -> String {
    if !merge_transient_retry_enabled()
        || is_secondary_limit(&message)
        || !boss_github::availability::is_rate_limit_failure(&message)
        || message.to_ascii_lowercase().contains("x-ratelimit-reset:")
    {
        return message;
    }
    match github_rate_limit_reset_secs().await {
        Some(epoch) => format!("{message}\nx-ratelimit-reset: {epoch}"),
        None => message,
    }
}

async fn github_rate_limit_reset_secs() -> Option<i64> {
    let output = gh_scope(callers::MERGE_WHEN_READY, gh_output(&["api", "rate_limit"]))
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_github_rate_limit_reset(&serde_json::from_slice(&output.stdout).ok()?)
}

fn parse_github_rate_limit_reset(body: &serde_json::Value) -> Option<i64> {
    let resources = body.get("resources");
    ["graphql", "core"]
        .into_iter()
        .filter_map(|bucket| resources?.get(bucket))
        .filter(|bucket| bucket.get("remaining").and_then(|v| v.as_i64()) == Some(0))
        .filter_map(|bucket| bucket.get("reset").and_then(|v| v.as_i64()))
        .max()
}

fn server_deadline(text: &str, now: i64) -> i64 {
    let mut deadline = now;
    for line in text.lines() {
        if let Some((_, value)) = line.split_once("retry-after:") {
            let value = value.trim();
            if let Some(seconds) = boss_engine_utils::reset_time::parse_retry_after_secs(line) {
                deadline = deadline.max(now.saturating_add(seconds.min(i64::MAX as u64) as i64));
            } else if let Ok(date) = chrono::DateTime::parse_from_rfc2822(value) {
                deadline = deadline.max(date.timestamp());
            }
        }
        if !is_secondary_limit(text)
            && let Some((_, value)) = line.split_once("x-ratelimit-reset:")
            && let Some(epoch) = value.split_whitespace().next().and_then(|v| v.parse::<i64>().ok())
        {
            deadline = deadline.max(epoch);
        }
    }
    deadline
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn server_deadlines_are_minimums() {
        assert_eq!(server_deadline("retry-after: 120", 100), 220);
        assert_eq!(server_deadline("x-ratelimit-reset: 500\nretry-after: 120", 100), 500);
        assert_eq!(
            server_deadline("retry-after: Fri, 01 Jan 2027 00:00:00 GMT", 100),
            1798761600
        );
        assert_eq!(server_deadline("retry-after: garbage\nx-ratelimit-reset: 0", 100), 100);
    }

    #[tokio::test]
    async fn secondary_limits_do_not_inherit_primary_window_resets() {
        let message = "You have exceeded a secondary rate limit".to_string();
        assert_eq!(annotate_rate_limit_deadline(message.clone()).await, message);
        assert_eq!(
            server_deadline(&format!("{message}\nx-ratelimit-reset: 5000"), 100),
            100
        );
    }

    #[test]
    fn only_exhausted_buckets_supply_reset_deadlines() {
        assert_eq!(
            parse_github_rate_limit_reset(&serde_json::json!({
                "resources": {
                    "graphql": { "remaining": 4999, "reset": 5000 },
                    "core": { "remaining": 0, "reset": 300 }
                }
            })),
            Some(300)
        );
        assert_eq!(
            parse_github_rate_limit_reset(&serde_json::json!({
                "resources": {
                    "graphql": { "remaining": 4999, "reset": 5000 },
                    "core": { "remaining": 1, "reset": 6000 }
                }
            })),
            None
        );
    }

    #[test]
    fn rate_limit_payloads_yield_the_graphql_reset() {
        assert_eq!(
            parse_github_rate_limit_reset(&serde_json::json!({
                "resources": { "graphql": { "limit": 5000, "remaining": 0, "reset": 1798761600 } }
            })),
            Some(1798761600)
        );
        assert_eq!(parse_github_rate_limit_reset(&serde_json::json!({})), None);
    }

    #[test]
    fn unanswered_card_message_names_the_cause() {
        assert_eq!(
            MergeNotAnswered::new("GraphQL: API rate limit already exceeded").card_message(),
            "GitHub is rate-limiting this merge; try again shortly."
        );
        assert_eq!(
            MergeNotAnswered::new("HTTP 502: Bad Gateway").card_message(),
            "GitHub is temporarily unavailable; try merging again shortly."
        );
    }

    #[tokio::test]
    async fn kill_switch_off_skips_rate_limit_lookup_and_retry_scheduling() {
        let db = WorkDb::open_in_memory().unwrap();
        let message = "GraphQL: API rate limit already exceeded for user ID 401512.".to_string();
        let error = MergeNotAnswered::new(message.clone());
        with_merge_transient_retry_enabled(false, async {
            assert_eq!(annotate_rate_limit_deadline(message.clone()).await, message);
            assert!(!schedule_merge_retry(&db, "intent-1", &error, 1000).unwrap());
        })
        .await;
    }
}
