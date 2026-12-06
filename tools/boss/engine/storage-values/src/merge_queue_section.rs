//! Board ordering for a merge request that GitHub has accepted but not yet
//! reported a queue position for. Shared by the merge poller and by storage
//! writers that record a request, so the two never sort differently.

/// `section_order` sentinel for a queued PR whose GitHub queue position
/// wasn't reported (rare — schema allows it). Sorts below every PR with a
/// real numbered position but above the merge-when-ready bucket.
pub const QUEUED_NO_POSITION_SECTION_ORDER: i64 = 500_000;

/// The `merge_queue_detail` JSON for a freshly recorded GitHub merge request
/// whose queue position GitHub has not reported yet, optionally carrying the
/// derived GitHub merge-queue URL (`https://github.com/<owner>/<repo>/queue/<base>`).
pub fn queued_no_position_detail_with_url(queue_url: Option<&str>) -> String {
    let queue_url = queue_url.map(str::trim).filter(|s| !s.is_empty());
    serde_json::json!({
        "source": "github",
        "position": null,
        "state": null,
        "enqueued_at": null,
        "section_order": QUEUED_NO_POSITION_SECTION_ORDER,
        "queue_url": queue_url,
    })
    .to_string()
}

/// The `merge_queue_detail` JSON for a freshly recorded merge request whose
/// queue position GitHub has not reported yet.
pub fn queued_no_position_detail() -> String {
    queued_no_position_detail_with_url(None)
}

/// Minimal `merge_queue_detail` JSON for a locally-pending GitHub merge request
/// (for example an active `waiting_for_checks` merge intent before GitHub has
/// armed auto-merge or created a queue entry). Carries only `source` and
/// `queue_url` so the card stays out of the Merging lane while the popover can
/// still render the `"Open merge queue"` link.
pub fn pending_github_detail(queue_url: &str) -> String {
    serde_json::json!({
        "source": "github",
        "queue_url": queue_url.trim(),
    })
    .to_string()
}

/// Whether `raw` is a GitHub `merge_queue_detail` blob that has no
/// `section_order` (the locally-pending shape). Used when restoring a
/// `'queued'` lane so a pending blob is not kept via `COALESCE`.
pub fn github_detail_lacks_section_order(raw: &str) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    parsed.get("source").and_then(|v| v.as_str()) == Some("github")
        && parsed.get("section_order").and_then(|v| v.as_i64()).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_carries_the_sentinel_order() {
        let detail = queued_no_position_detail();
        let parsed: serde_json::Value = serde_json::from_str(&detail).expect("valid JSON");
        assert_eq!(parsed["source"], serde_json::json!("github"));
        assert_eq!(parsed["section_order"], serde_json::json!(500_000));
        assert!(parsed["position"].is_null());
        assert!(parsed["queue_url"].is_null());
    }

    #[test]
    fn detail_with_url_embeds_source_and_queue_url() {
        let detail = queued_no_position_detail_with_url(Some("https://github.com/spinyfin/mono/queue/main"));
        let parsed: serde_json::Value = serde_json::from_str(&detail).expect("valid JSON");
        assert_eq!(parsed["source"], serde_json::json!("github"));
        assert_eq!(parsed["section_order"], serde_json::json!(500_000));
        assert_eq!(
            parsed["queue_url"],
            serde_json::json!("https://github.com/spinyfin/mono/queue/main")
        );
    }

    #[test]
    fn pending_github_detail_carries_only_source_and_queue_url() {
        let detail = pending_github_detail("https://github.com/spinyfin/mono/queue/release/v2");
        let parsed: serde_json::Value = serde_json::from_str(&detail).expect("valid JSON");
        assert_eq!(parsed["source"], serde_json::json!("github"));
        assert_eq!(
            parsed["queue_url"],
            serde_json::json!("https://github.com/spinyfin/mono/queue/release/v2")
        );
        assert!(parsed.get("position").is_none());
        assert!(parsed.get("section_order").is_none());
    }

    #[test]
    fn pending_github_detail_escapes_quotes_in_the_url() {
        let detail = pending_github_detail(r#"https://github.com/acme/"quoted"/queue/main"#);
        let parsed: serde_json::Value = serde_json::from_str(&detail).expect("valid JSON");
        assert_eq!(
            parsed["queue_url"],
            serde_json::json!(r#"https://github.com/acme/"quoted"/queue/main"#)
        );
    }

    #[test]
    fn github_detail_lacks_section_order_detects_pending_shape() {
        assert!(github_detail_lacks_section_order(
            r#"{"source":"github","queue_url":"https://github.com/acme/widgets/queue/main"}"#
        ));
        assert!(!github_detail_lacks_section_order(&queued_no_position_detail()));
        assert!(!github_detail_lacks_section_order(
            r#"{"source":"trunk","queue_url":"https://app.trunk.io/x/merge-queue/y"}"#
        ));
        assert!(!github_detail_lacks_section_order("not-json"));
    }
}
