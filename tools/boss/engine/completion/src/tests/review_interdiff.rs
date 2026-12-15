use super::*;
use crate::review_interdiff::line_count;
use crate::review_size_gate::{ReviewSizePolicy, noop_skip_outcome};
use boss_feature_flags::{ExperimentArm, MIN_REVIEW_CHANGED_LINES_V2_EXPERIMENT as KEY};
use serde_json::{Value, json};

fn file(name: &str, patch: &str) -> Value {
    json!({"filename": name, "status": "modified", "patch": patch,
        "additions": patch.split('\n').filter(|s| s.starts_with('+')).count(),
        "deletions": patch.split('\n').filter(|s| s.starts_with('-')).count()})
}

fn patch(patch: &str) -> String {
    json!([file("code.rs", patch)]).to_string()
}

#[test]
fn pure_rebase_ignores_positions_headings_and_upstream_context() {
    let before = patch("@@ -1,2 +1,3 @@ old heading\n context\n+added\n tail");
    let after = patch("@@ -20,2 +20,3 @@ new heading\n upstream context\n+added\n tail");
    assert_eq!(line_count(&before, &after).unwrap(), 0);
}

#[test]
fn fast_forward_and_rebase_with_an_edit_count_only_signed_content_changes() {
    let before = patch("@@ -1 +1,2 @@\n context\n+original");
    for position in [1, 30] {
        let after = patch(&format!("@@ -{position} +{position},3 @@\n context\n+original\n+new"));
        assert_eq!(line_count(&before, &after).unwrap(), 1);
        let edited = patch(&format!("@@ -{position} +{position},2 @@\n context\n+edited"));
        assert_eq!(line_count(&before, &edited).unwrap(), 2);
    }
}

#[test]
fn reverted_additions_duplicates_signs_and_file_paths_count() {
    let before = patch("@@ -0,0 +1,2 @@\n+same\n+same");
    let after = patch("@@ -0,0 +1 @@\n+same");
    assert_eq!(line_count(&before, &after).unwrap(), 1);
    assert_eq!(line_count(&before, "[]").unwrap(), 2);
    let removed = patch("@@ -1 +0,0 @@\n-same");
    assert_eq!(line_count(&after, &removed).unwrap(), 2);
    let multiple = json!([
        file("code.rs", "@@ -0,0 +1 @@\n+same"),
        file("other.rs", "@@ -0,0 +1,2 @@\n+same\n+second")
    ])
    .to_string();
    assert_eq!(line_count(&after, &multiple).unwrap(), 2);
    let moved = json!([file("other.rs", "@@ -0,0 +1 @@\n+same")]).to_string();
    assert_eq!(line_count(&after, &moved).unwrap(), 2);
}

#[test]
fn line_endings_are_content() {
    let lf = patch("@@ -0,0 +1 @@\n+same");
    let crlf = patch("@@ -0,0 +1 @@\n+same\r");
    let no_newline = patch("@@ -0,0 +1 @@\n+same\n\\ No newline at end of file");
    assert_eq!(line_count(&lf, &crlf).unwrap(), 2);
    assert_eq!(line_count(&lf, &no_newline).unwrap(), 2);
}

fn invalid_measurements() -> Vec<String> {
    let valid = file("a.rs", "@@ -0,0 +1 @@\n+line");
    let mut cases = vec!["not json".into(), "null".into()];
    for count in [300, 301] {
        cases.push(
            Value::Array(
                (0..count)
                    .map(|i| file(&format!("{i}.rs"), "@@ -0,0 +1 @@\n+x"))
                    .collect(),
            )
            .to_string(),
        );
    }
    for (key, value) in [
        ("patch", Value::Null), // omitted text or binary patch
        ("patch", json!("")),
        ("patch", json!("@@ -0,0 +1,2 @@\n+line")), // truncated hunk
        ("additions", json!(2)),                    // omitted complete hunk
        ("additions", Value::Null),
        ("filename", json!("")),
        ("status", json!("renamed")),
    ] {
        let mut entry = valid.clone();
        entry[key] = value;
        cases.push(json!([entry]).to_string());
    }
    cases.push(json!([valid.clone(), valid]).to_string());
    cases.push(json!([{"filename":"binary.png", "status":"modified", "additions":0, "deletions":0}]).to_string());
    cases
}

async fn measured_gate(before: Result<String, String>, after: Result<String, String>) -> Option<&'static str> {
    let workspace = tempdir().unwrap();
    let (_dir, db, _task, exec, _staged, branch) = noop_skip_fixture(workspace.path(), Some("old"));
    let verifier = StubBranchVerifier::ok(&branch);
    verifier.set_head_oid(Ok("new".into())).await;
    verifier
        .compare_files_results
        .lock()
        .await
        .insert(("unchanged-base".into(), "old".into()), before);
    verifier
        .compare_files_results
        .lock()
        .await
        .insert(("unchanged-base".into(), "new".into()), after);
    noop_skip_outcome(
        verifier.as_ref(),
        "https://github.com/spinyfin/mono/pull/88",
        &db.get_execution(&exec).unwrap(),
        1,
        Some("old"),
        None,
        ReviewSizePolicy::Interdiff,
    )
    .await
    .reason
}

#[tokio::test]
async fn every_measurement_failure_runs_review_for_either_head() {
    for invalid in invalid_measurements() {
        assert!(line_count("[]", &invalid).is_err(), "{invalid}");
        assert_eq!(measured_gate(Ok("[]".into()), Ok(invalid.clone())).await, None);
        assert_eq!(measured_gate(Ok(invalid), Ok("[]".into())).await, None);
    }
    for error in ["API unavailable", "reviewed SHA not found (404)"] {
        assert_eq!(measured_gate(Err(error.into()), Ok("[]".into())).await, None);
        assert_eq!(measured_gate(Ok("[]".into()), Err(error.into())).await, None);
    }
}

#[tokio::test]
async fn treatment_boundary_is_strict_and_zero_uses_empty_diff() {
    assert_eq!(
        measured_gate(Ok("[]".into()), Ok("[]".into())).await,
        Some("empty_diff")
    );
    for (count, reason) in [
        (1, Some("trivial_diff")),
        (19, Some("trivial_diff")),
        (20, None),
        (21, None),
    ] {
        let content = (0..count).map(|i| format!("+line{i}")).collect::<Vec<_>>().join("\n");
        assert_eq!(
            measured_gate(Ok("[]".into()), Ok(patch(&format!("@@ -0,0 +1,{count} @@\n{content}")))).await,
            reason
        );
    }
}

#[tokio::test]
async fn first_review_and_sha_ordering_precede_measurement_and_missing_shas_fail_open() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _task, exec, _staged, branch) = noop_skip_fixture(workspace.path(), Some("old"));
    let execution = db.get_execution(&exec).unwrap();
    let verifier = StubBranchVerifier::ok(&branch); // no compare response: would fail
    for (cycle, last, head, expected) in [
        (0, Some("same"), "same", None),
        (1, None, "same", None),
        (1, Some("same"), "same", Some("sha_unchanged")),
        (1, Some(""), "", None),
        (1, Some("old"), "", None),
    ] {
        let result = noop_skip_outcome(
            verifier.as_ref(),
            "https://github.com/spinyfin/mono/pull/88",
            &execution,
            cycle,
            last,
            Some(head.into()),
            ReviewSizePolicy::Interdiff,
        )
        .await;
        assert_eq!(result.reason, expected);
    }
    verifier.set_head_oid(Err("missing head".into())).await;
    assert_eq!(
        noop_skip_outcome(
            verifier.as_ref(),
            "https://github.com/spinyfin/mono/pull/88",
            &execution,
            1,
            Some("old"),
            None,
            ReviewSizePolicy::Interdiff
        )
        .await
        .reason,
        None
    );
    for base in [Ok(String::new()), Err("base API unavailable".into())] {
        verifier.set_base_ref(base).await;
        assert_eq!(
            noop_skip_outcome(
                verifier.as_ref(),
                "https://github.com/spinyfin/mono/pull/88",
                &execution,
                1,
                Some("old"),
                Some("new".into()),
                ReviewSizePolicy::Interdiff
            )
            .await
            .reason,
            None
        );
    }
}

#[tokio::test]
async fn control_flag_off_and_master_off_keep_operator_compare_policy() {
    let workspace = tempdir().unwrap();
    let (dir, db, task, exec, _staged, branch) = noop_skip_fixture(workspace.path(), Some("old"));
    let flags = crate::feature_flags::FeatureFlagsStore::new(dir.path().join("flags.toml"));
    let verifier = StubBranchVerifier::ok(&branch);
    verifier.set_diff_line_count(Ok(25)).await;
    let execution = db.get_execution(&exec).unwrap();
    let split = boss_feature_flags::MIN_REVIEW_CHANGED_LINES_V2_AB_SPLIT_FLAG;
    for (enabled, master) in [(false, true), (true, false)] {
        flags.set(KEY, enabled).unwrap();
        flags.set("token_experiments", master).unwrap();
        let policy = ReviewSizePolicy::resolve(&db, &flags, &task, 30);
        assert!(matches!(policy, ReviewSizePolicy::Legacy(30)));
        assert_eq!(
            noop_skip_outcome(
                verifier.as_ref(),
                "https://github.com/spinyfin/mono/pull/88",
                &execution,
                1,
                Some("old"),
                Some("new".into()),
                policy
            )
            .await
            .reason,
            Some("trivial_diff")
        );
    }
    flags.set("token_experiments", true).unwrap();
    flags.set(KEY, true).unwrap();
    flags.set(split, false).unwrap();
    assert!(matches!(
        ReviewSizePolicy::resolve(&db, &flags, &task, 999),
        ReviewSizePolicy::Interdiff
    ));
    flags.set(split, true).unwrap();
    for _ in 0..100 {
        let candidate = create_test_chore(&db, create_product(&db), "Control family").id;
        if crate::review_guide_capture::family_arm(&db, &flags, &candidate, KEY) == Some(ExperimentArm::Control) {
            let policy = ReviewSizePolicy::resolve(&db, &flags, &candidate, 30);
            assert!(matches!(policy, ReviewSizePolicy::Legacy(30)));
            assert_eq!(
                noop_skip_outcome(
                    verifier.as_ref(),
                    "https://github.com/spinyfin/mono/pull/88",
                    &execution,
                    1,
                    Some("old"),
                    Some("new".into()),
                    policy
                )
                .await
                .reason,
                Some("trivial_diff")
            );
            return;
        }
    }
    panic!("no control family found");
}

#[tokio::test]
async fn missing_or_unavailable_base_tip_runs_review() {
    let verifier = StubBranchVerifier::ok("branch");
    for base in [Ok(String::new()), Err("base tip unavailable".into())] {
        *verifier.merge_base_result.lock().await = base;
        assert!(
            crate::review_interdiff::fetch(verifier.as_ref(), "spinyfin/mono", 88, "old", "new")
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn stop_completion_uses_interdiff_for_treated_family() {
    let logs = log_capture::install();
    let workspace = tempdir().unwrap();
    let (dir, db, task, exec, staged, branch) = noop_skip_fixture(workspace.path(), Some("old"));
    let verifier = StubBranchVerifier::ok(&branch);
    verifier.set_head_oid(Ok("new".into())).await;
    for head in ["old", "new"] {
        verifier.compare_files_results.lock().await.insert(
            ("unchanged-base".into(), head.into()),
            Ok(patch("@@ -0,0 +1 @@\n+same")),
        );
    }
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        dir.path().join("flags.toml"),
    ));
    // Exercise the legacy stop path rather than awaiting a terminal declaration.
    flags.set("worker_terminal_protocol", false).unwrap();
    flags.set("worker_proposals", false).unwrap();
    flags.set("run_done_proposals_seam", false).unwrap();
    flags.set("pr_created_proposals_seam", false).unwrap();
    flags.set(KEY, true).unwrap();
    flags
        .set(boss_feature_flags::MIN_REVIEW_CHANGED_LINES_V2_AB_SPLIT_FLAG, false)
        .unwrap();
    let handler = TestHarness::new(db.clone(), StubPrDetector::ok(None))
        .handler
        .with_staged_pr_urls(staged)
        .with_branch_verifier(verifier)
        .with_feature_flags(flags);
    let outcome = handler.on_stop(&exec).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert!(db.review_batches_for_cycle_root(&task).unwrap().is_empty());
    let text = String::from_utf8(logs.lock().clone()).unwrap();
    assert!(
        text.lines().any(|line| line.contains(&exec)
            && line.contains("re-review interdiff outcome")
            && line.contains("interdiff_lines=0 ")
            && line.contains("decision=\"empty_diff\"")
            && line.contains("skipped=true")),
        "expected the stop path to skip using the empty interdiff: {text}"
    );
}

#[tokio::test]
async fn outcomes_log_measurement_and_decision_for_size_bucketing() {
    let logs = log_capture::install();
    let workspace = tempdir().unwrap();
    let (_dir, db, _task, exec, _staged, branch) = noop_skip_fixture(workspace.path(), Some("old"));
    let execution = db.get_execution(&exec).unwrap();
    let verifier = StubBranchVerifier::ok(&branch);
    verifier
        .compare_files_results
        .lock()
        .await
        .insert(("unchanged-base".into(), "old".into()), Ok("[]".into()));
    for count in [1, 20] {
        let content = (0..count).map(|i| format!("+item{i}")).collect::<Vec<_>>().join("\n");
        verifier.compare_files_results.lock().await.insert(
            ("unchanged-base".into(), "new".into()),
            Ok(patch(&format!("@@ -0,0 +1,{count} @@\n{content}"))),
        );
        noop_skip_outcome(
            verifier.as_ref(),
            "https://github.com/spinyfin/mono/pull/88",
            &execution,
            1,
            Some("old"),
            Some("new".into()),
            ReviewSizePolicy::Interdiff,
        )
        .await;
    }
    let text = String::from_utf8(logs.lock().clone()).unwrap();
    let own = text
        .lines()
        .filter(|line| line.contains(&exec) && line.contains("re-review interdiff outcome"))
        .collect::<Vec<_>>();
    assert!(
        own.iter()
            .any(|line| line.contains("interdiff_lines=1 ") && line.contains("skipped=true")),
        "{own:?}"
    );
    assert!(
        own.iter()
            .any(|line| line.contains("interdiff_lines=20 ") && line.contains("skipped=false")),
        "{own:?}"
    );
}
