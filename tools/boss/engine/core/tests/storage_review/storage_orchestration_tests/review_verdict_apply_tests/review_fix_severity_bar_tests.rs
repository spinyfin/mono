//! The pre-merge revision gate in both arms of `review_fix_severity_bar`.
use super::*;
use boss_feature_flags::{REVIEW_FIX_SEVERITY_BAR_AB_SPLIT_FLAG, REVIEW_FIX_SEVERITY_BAR_EXPERIMENT};

/// `(severity, category, scope_expanding)`.
type Finding = (&'static str, &'static str, bool);

struct Applied {
    revision_description: Option<String>,
    comments: Vec<String>,
    revision_warranted: bool,
}

/// Apply one pre-merge verdict carrying `findings`, with every family in the treatment arm or
/// with the experiment off.
fn apply(treated: bool, findings: &[Finding]) -> Applied {
    let (dir, db) = open_db();
    let product = create_test_product(&db);
    let root = review_target(&db, &product.id);
    let (batch_id, proposal_id) = stage_finding_verdict(&db, &root, "head-sha", "low", "regression");
    let mut payload: serde_json::Value =
        serde_json::from_str(&finding_verdict_payload(&batch_id, "head-sha", "low", "regression")).unwrap();
    let template = payload["verdict"]["findings"][0].clone();
    payload["verdict"]["findings"] = findings
        .iter()
        .enumerate()
        .map(|(index, (severity, category, scoped))| {
            let mut finding = template.clone();
            finding["id"] = format!("F{index}").into();
            finding["severity"] = (*severity).into();
            finding["category"] = (*category).into();
            finding["title"] = format!("{severity} {category}").into();
            if *scoped {
                finding["scope_expanding"] = true.into();
                finding["scope_reason"] = "A".into();
            }
            finding
        })
        .collect::<Vec<_>>()
        .into();
    raw(&db)
        .execute(
            "UPDATE worker_proposals SET payload_json = ?2 WHERE id = ?1",
            rusqlite::params![proposal_id, payload.to_string()],
        )
        .unwrap();

    let flags = default_flags(dir.path());
    if treated {
        flags.set(REVIEW_FIX_SEVERITY_BAR_EXPERIMENT, true).unwrap();
        flags.set(REVIEW_FIX_SEVERITY_BAR_AB_SPLIT_FLAG, false).unwrap();
    }
    let comments = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&comments);
    let experiments = ReviewVerdictExperiments::new(flags).with_comment_poster(Arc::new(move |_, body| {
        sink.lock().unwrap().push(body.to_owned());
        Ok(())
    }));
    let result = crate::review_verdict_apply_sweep::apply_review_verdict_proposal_with(
        &db,
        &proposal_id,
        &FakePrStateChecker::always(PrOpenState::Open).with_head_sha("head-sha"),
        &|_| vec![],
        &experiments,
    )
    .unwrap();
    let comments = comments.lock().unwrap().clone();
    Applied {
        revision_description: result.remediation_id.map(|id| read_task(&db, &id).description),
        comments,
        revision_warranted: db.latest_review_verdict(&root).unwrap().unwrap().revision_warranted,
    }
}

#[test]
fn treatment_posts_one_comment_for_medium_findings_that_control_would_revise() {
    let findings = [
        ("medium", "regression", false),
        ("low", "agent_isms", false),
        ("medium", "correctness", false),
    ];
    let control = apply(false, &findings);
    assert!(control.revision_description.is_some());
    assert!(control.revision_warranted);
    assert!(control.comments.is_empty());

    let treatment = apply(true, &findings);
    assert!(treatment.revision_description.is_none());
    assert!(!treatment.revision_warranted);
    let [body] = treatment.comments.as_slice() else {
        panic!("expected exactly one comment, got {:?}", treatment.comments);
    };
    for title in ["medium regression", "low agent_isms", "medium correctness"] {
        assert!(body.contains(title), "{body}");
    }
}

#[test]
fn a_high_finding_still_revises_with_every_finding_in_both_arms() {
    for treated in [false, true] {
        let applied = apply(
            treated,
            &[("high", "correctness", false), ("medium", "regression", false)],
        );
        let description = applied.revision_description.expect("a high finding mints a revision");
        assert!(description.contains("high correctness"), "{description}");
        assert!(description.contains("medium regression"), "{description}");
        assert!(applied.comments.is_empty(), "the revision already carries them");
    }
}

#[test]
fn treatment_keeps_the_comment_when_only_a_scope_expanding_finding_is_high() {
    let applied = apply(true, &[("high", "correctness", true), ("medium", "regression", false)]);
    assert!(applied.revision_description.is_none());
    let [body] = applied.comments.as_slice() else {
        panic!("expected exactly one comment, got {:?}", applied.comments);
    };
    assert!(body.contains("medium regression"), "{body}");
    assert!(!body.contains("high correctness"), "{body}");
}
