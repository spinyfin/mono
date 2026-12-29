use super::*;

#[tokio::test]
async fn semantic_review_ends_definitive_failures_and_remembers_exact_head_approval() {
    use boss_engine_merge_intent_review::Decision;
    for verdict in [
        Decision::Equivalent("Same behavior".into()),
        Decision::AwaitingMainSnapshot("main comparison: 503 Service Unavailable".into()),
        Decision::NeedsReview("src/feature.rs changes enrollment".into()),
        Decision::NeedsReview("No repair review API key is configured".into()),
        Decision::StructuredNeedsReview(boss_protocol::MergeRepairReview {
            primary_concern: None,
            summary: "The conflict fix changes enrollment and needs review.".into(),
            items: vec![boss_protocol::MergeRepairReviewItem {
                file: "src/feature.rs".into(),
                description: "Enrolls every driver".into(),
            }],
            detail: "The conflict fix enrolls drivers excluded before the fix.".into(),
        }),
    ] {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let repair = conflict_attempt(&f, APPROVED, "base");
        f.db.mark_conflict_resolution_succeeded(&repair, Some(FIXED)).unwrap();
        f.probe(FIXED, "success");
        let review = VerdictReview {
            repaired: FIXED,
            verdict: verdict.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
        match verdict {
            Decision::AwaitingMainSnapshot(detail) => {
                assert!(f.github.merges().is_empty());
                let held = f.standing().expect("missing main evidence keeps the merge request");
                assert_eq!(held.approved_head_sha.as_deref(), Some(APPROVED));
                assert!(held.detail.unwrap().contains(&detail));
                assert!(f.open_decision_chores().is_empty());
                settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
                assert!(f.open_decision_chores().is_empty());
            }
            Decision::Equivalent(_) => {
                assert_eq!(f.github.merges(), [FIXED]);
                for count in 2..=MAX_AUTOMATIC_MERGES {
                    f.attempt_ended();
                    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
                    assert_eq!(f.github.merges(), vec![FIXED; count as usize]);
                    assert_eq!(f.standing().unwrap().automatic_merges, count);
                }
                f.attempt_ended();
                settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
                assert_eq!(f.github.merges(), vec![FIXED; MAX_AUTOMATIC_MERGES as usize]);
                assert_eq!(
                    f.on_card().unwrap().reason.as_deref(),
                    Some(MERGE_INTENT_REASON_REMERGE_LIMIT)
                );
            }
            Decision::StructuredNeedsReview(finding) => {
                assert!(f.github.merges().is_empty());
                let held = f
                    .standing()
                    .expect("structured repair review hold must keep the intent and ask the owner");
                assert_eq!(
                    held.reason.as_deref(),
                    Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
                );
                assert_eq!(
                    held.detail.as_deref(),
                    Some(format!("Review before merging: {}", finding.summary).as_str())
                );
                assert_eq!(
                    f.open_decision_chores().len(),
                    1,
                    "a plain-language owner decision chore must be raised for structured review"
                );
                let (error_class, stored): (Option<String>, String) =
                    f.db.connect()
                        .unwrap()
                        .query_row(
                            "SELECT error_class, detail FROM merge_intent_review_attempts WHERE intent_id = ?1 AND head_sha = ?2",
                            rusqlite::params![held.id, FIXED],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .unwrap();
                assert_eq!(error_class, None);
                assert_eq!(
                    serde_json::from_str::<boss_protocol::MergeRepairReview>(&stored).unwrap(),
                    finding
                );
                // Re-running settle on the same head is idempotent (no duplicate model call or chore).
                settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
                assert_eq!(f.open_decision_chores().len(), 1);
            }
            Decision::NeedsOwnerJudgement(escalation) => {
                assert!(f.github.merges().is_empty());
                let held = f
                    .standing()
                    .expect("owner judgement hold must keep the intent and ask the owner");
                assert_eq!(
                    held.reason.as_deref(),
                    Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
                );
                assert!(held.detail.unwrap().contains(&escalation.summary));
                assert_eq!(f.open_decision_chores().len(), 1);
            }
            Decision::ComparisonUnavailable { .. } | Decision::CannotVerifyRebase(_) | Decision::ReviewPending => {
                unreachable!("not in this table")
            }
            Decision::NeedsReview(detail) => {
                assert!(f.github.merges().is_empty());
                let held = f
                    .standing()
                    .expect("repair review hold must keep the intent and ask the owner");
                assert_eq!(
                    held.reason.as_deref(),
                    Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
                );
                assert!(held.detail.unwrap().contains(&detail));
                assert_eq!(
                    f.open_decision_chores().len(),
                    1,
                    "a plain-language owner decision chore must be raised"
                );
                // Re-running settle on the same head is idempotent (no duplicate model call or chore).
                settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
                assert_eq!(f.open_decision_chores().len(), 1);
            }
        }
        assert_eq!(review.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
