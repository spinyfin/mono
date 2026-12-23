use super::BedrockConcurrencyLimit;

impl BedrockConcurrencyLimit {
    /// Progress for text clients. Missing counters from an older engine are
    /// unknown, not zero. The denominator matches the limiter's attempt share.
    pub fn progress_line(&self) -> Option<String> {
        if !self.adaptive_enabled || self.limit >= self.max_limit {
            return None;
        }
        let active = self.probe_active_secs?;
        let admitted = self.probe_admitted_requests?;
        let throttled = self.probe_throttled_attempts?;
        let seconds = self.step_up_min_active_secs?.saturating_sub(active);
        let requests = self.step_up_min_admitted_requests?.saturating_sub(admitted);
        let threshold = self.step_up_max_throttled_bps?;
        let total = admitted.saturating_add(throttled);
        let percent = if total == 0 {
            0.0
        } else {
            throttled as f64 * 100.0 / total as f64
        };
        let share = format!(
            "Throttled so far: {percent:.2}% (must stay under {}%).",
            f64::from(threshold) / 100.0
        );
        let next = self.next_limit?;
        let minutes = seconds.div_ceil(60);
        let time = format!(
            "{minutes} more active {}",
            if minutes == 1 { "minute" } else { "minutes" }
        );
        let count = format!("{requests} more {}", if requests == 1 { "request" } else { "requests" });
        let remaining = match (seconds > 0, requests > 0) {
            (true, true) => format!("{time} and {count}"),
            (true, false) => format!("{time}; request requirement met"),
            (false, true) => format!("{count}; active time requirement met"),
            (false, false) => "time and request requirements met".to_owned(),
        };
        let outcome = if total > 0 && u128::from(throttled) * 10_000 >= u128::from(total) * u128::from(threshold) {
            format!(
                "Window progress: {remaining}. At this throttled share, the completed window will restart instead of raising the limit."
            )
        } else {
            format!("Next increase, to {next}: {remaining}.")
        };
        Some(format!(
            "{outcome} {share} Minutes count only while Bedrock is running at its limit."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> BedrockConcurrencyLimit {
        BedrockConcurrencyLimit::builder()
            .limit(1)
            .max_limit(3)
            .occupancy(1)
            .adaptive_enabled(true)
            .probe_active_secs(0)
            .probe_admitted_requests(0)
            .probe_throttled_attempts(0)
            .step_up_min_active_secs(1800)
            .step_up_min_admitted_requests(100)
            .step_up_max_throttled_bps(500)
            .next_limit(2)
            .build()
    }

    #[test]
    fn progress_omits_met_requirements_and_rounds_time_up() {
        let mut cap = fresh();
        assert!(
            cap.progress_line()
                .unwrap()
                .contains("30 more active minutes and 100 more requests")
        );
        cap.probe_active_secs = Some(1081);
        cap.probe_admitted_requests = Some(62);
        assert!(
            cap.progress_line()
                .unwrap()
                .contains("12 more active minutes and 38 more requests")
        );
        cap.probe_active_secs = Some(1800);
        assert!(
            cap.progress_line()
                .unwrap()
                .contains("38 more requests; active time requirement met")
        );
        cap.probe_active_secs = Some(1799);
        cap.probe_admitted_requests = Some(100);
        assert!(
            cap.progress_line()
                .unwrap()
                .contains("1 more active minute; request requirement met")
        );
    }

    #[test]
    fn throttle_boundary_uses_all_attempts_and_strict_comparison() {
        let mut cap = fresh();
        cap.probe_admitted_requests = Some(95);
        for (throttled, restarts) in [(4, false), (5, true), (6, true)] {
            cap.probe_throttled_attempts = Some(throttled);
            assert_eq!(cap.progress_line().unwrap().contains("will restart"), restarts);
        }
        cap.step_up_max_throttled_bps = Some(1000);
        assert!(!cap.progress_line().unwrap().contains("will restart"));
        assert!(cap.progress_line().unwrap().contains("under 10%"));
    }

    #[test]
    fn maximum_off_and_old_payload_have_no_progress() {
        let mut cap = fresh();
        cap.limit = 3;
        assert!(cap.progress_line().is_none());
        cap.limit = 1;
        cap.adaptive_enabled = false;
        assert!(cap.progress_line().is_none());
        let old: BedrockConcurrencyLimit = serde_json::from_value(serde_json::json!({
            "limit": 1, "max_limit": 3, "occupancy": 1, "adaptive_enabled": true
        }))
        .unwrap();
        assert!(old.progress_line().is_none());
        assert!(old.probe_active_secs.is_none());
        let cap = fresh();
        let decoded: BedrockConcurrencyLimit = serde_json::from_value(serde_json::to_value(&cap).unwrap()).unwrap();
        assert_eq!(decoded, cap);
    }
}
