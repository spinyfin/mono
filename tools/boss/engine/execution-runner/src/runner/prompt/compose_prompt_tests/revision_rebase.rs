use super::*;
use boss_work_db::WorkDbTestCreators;
use boss_work_db_test_support::WorkDbFixtures as _;

#[test]
fn conflict_prompt_uses_the_diagnosed_tip_independently_of_the_recorded_base() {
    let mut attempt = sample_conflict_attempt();
    let mut diagnosis: crate::conflict_diagnosis::ConflictDiagnosis =
        serde_json::from_str(attempt.conflict_diagnosis.as_deref().unwrap()).unwrap();
    diagnosis.schema_version = 2;
    diagnosis.base_sha = "fetched-tip".into();
    attempt.conflict_diagnosis = Some(serde_json::to_string(&diagnosis).unwrap());
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&revision_task_with_created_via(None, "merge-conflict:crz_frag_01"))
            .workspace_path(Path::new("/tmp/workspace"))
            .conflict_attempt(&attempt)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(prompt.contains("Schema v2. Base sha `fetched-tip`"), "{prompt}");
    assert!(prompt.contains("`src/lib.rs`"));
}

#[test]
fn a_main_red_resume_rebases_before_edits_and_preserves_the_existing_gate() {
    for bazel in [true, false] {
        for recovered in [true, false] {
            let prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&revision_execution("https://github.com/org/repo/pull/77"))
                    .work_item(&revision_task_with_created_via(None, "operator"))
                    .main_red_resume(true)
                    .workspace_path(Path::new("/tmp/workspace"))
                    .bookmark_recovery(&("recovery".into(), recovered))
                    .bazel_workspace(bazel)
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .build(),
            );
            let rebase = prompt.find("workspace local-rebase --pr").unwrap();
            assert!(
                rebase
                    < prompt
                        .find("1. After the mandatory rebase, make the requested change")
                        .unwrap()
            );
            assert!(prompt.contains("must retain every commit and its description"));
            assert!(prompt.contains("integrating the PR's intent and the base branch's changes"));
            assert!(prompt.contains("Only `mergeable` permits delivery"));
            assert!(prompt.contains("`head_confirmed`"));
            assert!(prompt.contains("valid to have NO new commit"));
            assert!(!prompt.contains("Start making your changes directly"));
            assert!(!prompt.contains("continue making changes directly"));
            assert!(prompt.contains("including a parent PR branch for stacked PRs"));
            assert!(prompt.contains("Empty diff and no-changes-needed"));
            assert!(prompt.contains("must report `MERGEABLE` before declaring"));
            if bazel {
                assert!(prompt.contains("full `bazel build` + `bazel test` gate before pushing"));
            } else {
                assert!(prompt.contains("non-Bazel repository"));
            }
        }
    }
}

#[test]
fn dispatch_notice_reads_the_revision_chain_roots_conflict_snapshot() {
    use crate::test_support::{create_test_chore_manual, create_test_product_named};
    use crate::work::{FakePrStateChecker, PrOpenState};
    let (_dir, db) = crate::test_support::open_db();
    let product = create_test_product_named(&db, "revision prompt");
    let parent = create_test_chore_manual(&db, product.id.clone(), "Parent");
    let pr = "https://github.com/org/repo/pull/77";
    db.update_work_item(
        &parent.id,
        crate::work::WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let revision = db
        .fixture_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&parent.id)
                .description("Address review")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let mut execution = revision_execution(pr);
    execution.work_item_id = revision.id;
    for (mergeable, expected) in [
        ("CONFLICTING", true),
        ("conflicting", true),
        ("MERGEABLE", false),
        ("mergeable", false),
        ("UNKNOWN", false),
        ("unknown", false),
    ] {
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_mergeable_state = ?2 WHERE id = ?1",
                rusqlite::params![parent.id, mergeable],
            )
            .unwrap();
        let notice = super::super::revision_rebase::revision_conflict_notice(&db, &execution).unwrap();
        assert_eq!(
            notice.contains("Conflict known at dispatch"),
            expected,
            "mergeable={mergeable}"
        );
        if expected {
            assert!(notice.contains("conflicts with `main`"), "{notice}");
            assert!(
                notice.contains("this revision absorbs resolving that conflict"),
                "{notice}"
            );
            assert!(notice.contains("Rebase first, preserve both sides"), "{notice}");
            assert!(notice.contains("no conflicting-file list"), "{notice}");
            assert!(
                notice.contains("Completion is rejected if the pushed head still conflicts"),
                "{notice}"
            );
        }
    }
    // Even when pr_mergeable_state has not been polled to `conflicting` yet (or on a
    // queue-eviction conflict where GitHub still reports `mergeable`), an active
    // `conflict_resolutions` attempt on the chain root triggers the notice with its base branch.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'mergeable' WHERE id = ?1",
            [&parent.id],
        )
        .unwrap();
    let attempt = db
        .insert_conflict_resolution(crate::work::ConflictResolutionInsertInput {
            product_id: product.id,
            work_item_id: parent.id.clone(),
            pr_url: pr.into(),
            pr_number: 77,
            head_branch: "feature".into(),
            base_branch: "main".into(),
            base_sha_at_trigger: None,
            head_sha_before: None,
        })
        .unwrap()
        .unwrap();
    db.set_conflict_resolution_diagnosis(&attempt.id,
        r#"{"schema_version":1,"base_sha":"base","head_sha":"head","files":[{"path":"src/review.rs","shape":"content"}],"error":null}"#).unwrap();
    let notice = super::super::revision_rebase::revision_conflict_notice(&db, &execution).unwrap();
    assert!(notice.contains("Conflict known at dispatch"), "{notice}");
    assert!(notice.contains("conflicts with `main`"), "{notice}");
    assert!(notice.contains("src/review.rs"), "{notice}");

    // Dedicated `merge-conflict:*` revisions must NOT include the absorption clause.
    let conflict_rev = db
        .create_revision(
            boss_protocol::CreateRevisionInput::builder()
                .parent_task_id(&parent.id)
                .description("Resolve merge conflicts")
                .created_via(format!(
                    "{}{}",
                    crate::work::CREATED_VIA_MERGE_CONFLICT_PREFIX,
                    attempt.id
                ))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let mut conflict_exec = revision_execution(pr);
    conflict_exec.work_item_id = conflict_rev.id;
    let dedicated_notice = super::super::revision_rebase::revision_conflict_notice(&db, &conflict_exec).unwrap();
    assert!(
        dedicated_notice.contains("Conflict known at dispatch"),
        "{dedicated_notice}"
    );
    assert!(
        dedicated_notice.contains("conflicts with `main`."),
        "{dedicated_notice}"
    );
    assert!(
        !dedicated_notice.contains("absorbs"),
        "dedicated conflict revision must not say it absorbs the conflict: {dedicated_notice}"
    );
}
