//! GitHub's deadlines supplement the standing request's bounded retry policy.
use super::MergeNotAnswered;
use crate::work::WorkDb;
use anyhow::Result;

/// Schedule through the existing poller. Each attempt uses the normal executor
/// and gh_output budget accounting; there is no unmetered retry loop.
pub fn schedule_merge_retry(db: &WorkDb, intent_id: &str, error: &MergeNotAnswered, now: i64) -> Result<bool> {
    let text = error.to_string().to_ascii_lowercase();
    db.schedule_github_merge_retry(intent_id, now, server_deadline(&text, now), error.retry_reason())
}

impl MergeNotAnswered {
    pub fn retry_reason(&self) -> &'static str {
        if boss_github::availability::is_rate_limit_failure(&self.to_string()) {
            "GitHub rate limit"
        } else {
            "GitHub temporarily unavailable"
        }
    }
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
        if let Some((_, value)) = line.split_once("x-ratelimit-reset:")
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
}
