use super::*;
use crate::tests::{FakeLabelApi, flags_store, open_db, seed_review_chore};
use boss_work_db::WorkItemPatch;

#[tokio::test]
async fn priority_changes_replace_labels_and_switch_off_cleans_up() {
    let (dir, db) = open_db();
    let flags = flags_store(&dir);
    let api = FakeLabelApi::default();
    let pr = "https://github.com/spinyfin/mono/pull/102";
    let task = seed_review_chore(&db, "priority changes", pr);
    for (priority, expected) in [
        ("high", vec![("add", "high-priority")]),
        (
            "critical",
            vec![("remove", "high-priority"), ("add", "critical-priority")],
        ),
        ("medium", vec![("remove", "critical-priority")]),
        ("low", vec![]),
        ("high", vec![("add", "high-priority")]),
    ] {
        db.update_work_item_as_actor(
            &task,
            WorkItemPatch {
                priority: Some(priority.into()),
                ..Default::default()
            },
            "human",
        )
        .unwrap();
        api.clear_calls();
        reconcile_all(&db, &api, &HashMap::new(), 100, Some(&flags)).await;
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(op, label)| (op.into(), pr.into(), label.into()))
            .collect();
        assert_eq!(api.calls(), expected, "{priority}");
        api.clear_calls();
        reconcile_all(&db, &api, &HashMap::new(), 101, Some(&flags)).await;
        assert!(api.calls().is_empty());
    }
    flags.set(WORK_PRIORITY_LABELS.name(), false).unwrap();
    reconcile_all(&db, &api, &HashMap::new(), 102, Some(&flags)).await;
    assert_eq!(api.calls(), vec![("remove".into(), pr.into(), "high-priority".into())]);
}

#[tokio::test]
async fn restart_and_archive_remove_tracked_work_and_merge_labels() {
    let (dir, db) = open_db();
    let api = FakeLabelApi::default();
    let pr = "https://github.com/spinyfin/mono/pull/103";
    let task = seed_review_chore(&db, "archive", pr);
    db.update_work_item_as_actor(
        &task,
        WorkItemPatch {
            priority: Some("critical".into()),
            ..Default::default()
        },
        "human",
    )
    .unwrap();
    db.record_merge_intent(&task, pr, Some("sha")).unwrap();
    reconcile_all(&db, &api, &HashMap::new(), 100, None).await;
    assert_eq!(api.calls().len(), 2);
    drop(db);
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
    db.update_work_item(
        &task,
        WorkItemPatch {
            status: Some("archived".into()),
            ..Default::default()
        },
    )
    .unwrap();
    api.clear_calls();
    reconcile_all(&db, &api, &HashMap::new(), 101, None).await;
    assert_eq!(
        api.calls(),
        vec![
            ("remove".into(), pr.into(), "merge-requested".into()),
            ("remove".into(), pr.into(), "critical-priority".into()),
        ]
    );
    assert!(db.merge_priority_label_record(pr).unwrap().is_none());
}
