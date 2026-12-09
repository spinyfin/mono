use super::*;
use serde_json::{Value, json};

const POLICY: &[u8] = include_bytes!("../../../../../BOSS_AUTO_MERGE.json");

fn policy() -> Policy {
    Policy::parse(Some(POLICY)).unwrap()
}

fn file(path: &str, additions: u64, deletions: u64) -> ChangedFile {
    ChangedFile::builder()
        .path(path)
        .change(Change::Modified)
        .kind(FileKind::RegularText)
        .additions(additions)
        .deletions(deletions)
        .patch_complete(true)
        .build()
}

fn input() -> Input {
    Input {
        inventory: Inventory {
            complete: true,
            reported_files: 1,
            files: vec![file("tools/boss/docs/overview.md", 10, 5)],
        },
        root_kind: RootKind::Task,
        effort: Effort::Small,
        repairs: Some(vec![]),
    }
}

fn altered(edit: impl FnOnce(&mut Value)) -> Result<Policy, PolicyError> {
    let mut value: Value = serde_json::from_slice(POLICY).unwrap();
    edit(&mut value);
    Policy::parse(Some(&serde_json::to_vec(&value).unwrap()))
}

#[test]
fn initial_policy_is_observation_only_and_identity_uses_exact_bytes() {
    let p = policy();
    let result = p.evaluate(&input());
    assert_eq!(result.verdict, Verdict::EligibleForFurtherReview);
    assert_eq!(result.mode, Mode::Observe);
    assert_eq!(result.categories, [Category::Documentation]);
    assert_eq!(p.bytes(), POLICY);
    assert_eq!(result.policy_digest, p.digest());
    let mut whitespace = POLICY.to_vec();
    whitespace.push(b' ');
    assert_ne!(p.digest(), Policy::parse(Some(&whitespace)).unwrap().digest());
    let enforce = altered(|v| v["mode"] = json!("enforce")).unwrap();
    assert_eq!(enforce.evaluate(&input()).verdict, Verdict::EligibleForFurtherReview);
}

#[test]
fn size_boundaries_count_deletions_and_all_files() {
    let p = policy();
    let mut i = input();
    i.inventory.files[0].additions = 0;
    i.inventory.files[0].deletions = 200;
    assert!(p.evaluate(&i).reasons.is_empty());
    i.inventory.files[0].deletions = 201;
    assert_eq!(p.evaluate(&i).reasons, [Reason::ChangedLines]);
    i.inventory.files[0].additions = u64::MAX;
    assert_eq!(p.evaluate(&i).reasons, [Reason::ChangedLines]);
    i.inventory.files = (0..8)
        .map(|n| file(&format!("tools/boss/docs/{n}.md"), 25, 0))
        .collect();
    i.inventory.reported_files = 8;
    assert!(p.evaluate(&i).reasons.is_empty());
    i.inventory.files.push(file("tools/boss/docs/ninth.md", 0, 0));
    i.inventory.reported_files = 9;
    assert_eq!(p.evaluate(&i).reasons, [Reason::FileCount]);
    i.inventory.files.clear();
    i.inventory.reported_files = 0;
    assert_eq!(p.evaluate(&i).reasons, [Reason::FileCount]);
}

#[test]
fn globs_are_anchored_case_sensitive_and_deny_wins() {
    let p = policy();
    for (path, expected) in [
        ("tools/boss/docs/sub/note.md", Some(Category::Documentation)),
        ("tools/checkleft/userdoc/docs/note.md", Some(Category::Documentation)),
        (
            "tools/remote-execution/grafana/dashboards/test.json",
            Some(Category::DashboardPresentation),
        ),
        (
            "tools/boss/app-macos/Tests/BossTests/CardTests.swift",
            Some(Category::TestStrengthening),
        ),
        (
            "tools/boss/app-macos/Sources/Card.swift",
            Some(Category::SourceComments),
        ),
        ("tools/boss/docs/AGENTS.md", None),
        ("tools/boss/docs/designs/idea.md", None),
        ("tools/boss/docs/runbooks/recovery.md", None),
        ("tools/boss/docs/merge-intent.md", None),
        ("tools/boss/app-macos/Sources/Auth.swift", None),
        ("tools/boss/app-macos/Tests/BossTests/permissionsTests.swift", None),
        ("tools/boss/app-macos/Sources/nested/Card.swift", None),
        ("tools/boss/docs/BUILD.md", None),
        ("tools/boss/docs/migrations/change.md", None),
        ("tools/boss/engine/docs/note.md", None),
        ("prefix/tools/boss/docs/note.md", None),
        ("tools/boss/docs/note.MD", None),
        ("BOSS_AUTO_MERGE.json", None),
    ] {
        let mut i = input();
        i.inventory.files[0].path = path.into();
        let result = p.evaluate(&i);
        if let Some(category) = expected {
            assert_eq!(result.categories, [category], "{path}");
            assert!(result.reasons.is_empty(), "{path}");
        } else {
            assert_eq!(result.verdict, Verdict::ManualRequired, "{path}");
        }
    }
}

#[test]
fn invalid_paths_and_renames_cannot_hide_original_paths() {
    let p = policy();
    for path in [
        "",
        "/tools/boss/docs/note.md",
        "tools/boss/docs/../note.md",
        "tools/boss/docs/./note.md",
        "tools//boss/docs/note.md",
        "C:/note.md",
        "tools\\boss\\docs\\note.md",
        "tools/boss/docs/line\n.md",
    ] {
        let mut i = input();
        i.inventory.files[0].path = path.into();
        assert!(p.evaluate(&i).reasons.contains(&Reason::InvalidPath(path.into())));
    }
    let mut i = input();
    i.inventory.files[0].change = Change::Renamed;
    i.inventory.files[0].previous_path = Some("AGENTS.md".into());
    let result = p.evaluate(&i);
    assert!(result.reasons.contains(&Reason::DeniedPath("AGENTS.md".into())));
    assert!(
        result
            .reasons
            .contains(&Reason::UnsupportedChange(i.inventory.files[0].path.clone()))
    );
}

#[test]
fn incomplete_unknown_or_unsupported_evidence_fails_closed() {
    let p = policy();
    let original = input();
    for kind in [
        FileKind::Binary,
        FileKind::Symlink,
        FileKind::Submodule,
        FileKind::ModeChanged,
        FileKind::Generated,
        FileKind::Unknown,
    ] {
        let mut i = original.clone();
        i.inventory.files[0].kind = kind;
        assert_eq!(p.evaluate(&i).verdict, Verdict::ManualRequired);
    }
    for change in [Change::Deleted, Change::Renamed, Change::Unknown] {
        let mut i = original.clone();
        i.inventory.files[0].change = change;
        assert_eq!(p.evaluate(&i).verdict, Verdict::ManualRequired);
    }
    let mut i = original;
    i.inventory.complete = false;
    i.inventory.reported_files = 2;
    i.inventory.files[0].patch_complete = false;
    i.root_kind = RootKind::Unknown;
    i.effort = Effort::Unknown;
    i.repairs = None;
    assert_eq!(
        p.evaluate(&i).reasons,
        [
            Reason::IncompleteInventory,
            Reason::IncompletePatch(i.inventory.files[0].path.clone()),
            Reason::RootKind,
            Reason::Effort,
            Reason::UnknownRepairHistory
        ]
    );
    for repair in [Repair::CiFix, Repair::ConflictRemediation] {
        let mut i = input();
        i.repairs = Some(vec![repair]);
        assert_eq!(p.evaluate(&i).reasons, [Reason::RepairHistory]);
    }
}

#[test]
fn reasons_and_categories_are_independent_of_inventory_order() {
    let p = policy();
    let mut i = input();
    i.inventory.files.extend([
        file("AGENTS.md", 1, 0),
        file("tools/boss/docs/overview.md", 2, 0),
        file("other.txt", 1, 0),
    ]);
    i.inventory.reported_files = 4;
    let first = p.evaluate(&i);
    assert!(
        first
            .reasons
            .contains(&Reason::DuplicatePath("tools/boss/docs/overview.md".into()))
    );
    i.inventory.files.reverse();
    assert_eq!(first, p.evaluate(&i));
}

#[test]
fn malformed_policy_and_unknown_fields_are_errors() {
    assert!(matches!(Policy::parse(None), Err(PolicyError::Missing)));
    for bytes in [b"".as_slice(), b"{}", b"null", b"{", b"[]"] {
        assert!(Policy::parse(Some(bytes)).is_err());
    }
    for (key, value) in [
        ("schema_version", json!(2)),
        ("schema_version", json!(-1)),
        ("max_files", json!(0)),
        ("max_changed_lines", json!(0)),
        ("mode", json!("enabled")),
        ("criteria_version", json!(" ")),
        ("disable_review", json!(true)),
        ("allowed_efforts", json!(["unknown"])),
        ("allowed_root_kinds", json!(["other"])),
        ("deny_paths", json!([])),
    ] {
        assert!(altered(|v| v[key] = value).is_err(), "{key}");
    }
    assert!(altered(|v| v["categories"][0]["kind"] = json!("arbitrary_code")).is_err());
    assert!(altered(|v| v["categories"][0]["extra"] = json!(true)).is_err());
    assert!(altered(|v| v["categories"][0]["paths"] = json!(["["])).is_err());
    assert!(altered(|v| v["categories"][0]["paths"] = json!(["../**"])).is_err());
    assert!(altered(|v| v["categories"][1] = v["categories"][0].clone()).is_err());
    assert!(altered(|v| v["categories"][1]["paths"] = v["categories"][0]["paths"].clone()).is_err());
    let duplicate = String::from_utf8(POLICY.to_vec()).unwrap().replacen(
        "\"schema_version\": 1",
        "\"schema_version\": 1, \"schema_version\": 1",
        1,
    );
    assert!(Policy::parse(Some(duplicate.as_bytes())).is_err());
}

#[test]
fn overlapping_categories_fail_closed_at_evaluation() {
    let p = altered(|v| v["categories"][1]["paths"] = json!(["tools/boss/docs/*"])).unwrap();
    assert_eq!(
        p.evaluate(&input()).reasons,
        [Reason::AmbiguousCategory("tools/boss/docs/overview.md".into())]
    );
}

#[test]
fn malformed_input_is_not_defaulted_to_safe_facts() {
    let value = serde_json::to_value(input()).unwrap();
    for key in ["root_kind", "effort", "inventory"] {
        let mut v = value.clone();
        v.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<Input>(v).is_err());
    }
    for (key, replacement) in [
        ("kind", json!("mystery")),
        ("additions", json!(-1)),
        ("deletions", json!(null)),
        ("extra", json!(true)),
    ] {
        let mut v = value.clone();
        v["inventory"]["files"][0][key] = replacement;
        assert!(serde_json::from_value::<Input>(v).is_err());
    }
}
