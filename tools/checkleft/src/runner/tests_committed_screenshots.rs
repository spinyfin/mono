// Exercise the shipped repository policy through the real runner and wasm check.
async fn run_committed_screenshots_policy(paths: &[(&str, ChangeKind)]) -> Vec<Finding> {
    let root: serde_yaml::Value = serde_yaml::from_str(include_str!("../../../../CHECKS.yaml")).unwrap();
    let check = root["checks"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|entry| entry["id"].as_str() == Some("boss-ism/committed-screenshots"))
        .expect("repository screenshot policy");
    let temp = tempdir().unwrap();
    fs::write(
        temp.path().join("CHECKS.yaml"),
        serde_yaml::to_string(&serde_json::json!({ "checks": [check] })).unwrap(),
    )
    .unwrap();
    let files = paths
        .iter()
        .map(|(path, kind)| {
            let destination = temp.path().join(path);
            fs::create_dir_all(destination.parent().unwrap()).unwrap();
            // Binary contents must not prevent a path-only check from running.
            fs::write(destination, b"\x89PNG\r\n\x1a\n\0").unwrap();
            ChangedFile {
                path: (*path).into(),
                kind: *kind,
                old_path: None,
            }
        })
        .collect();
    let runner = Runner::with_external(
        Arc::new(CheckRegistry::new()),
        Arc::new(ConfigResolver::new(temp.path()).unwrap()),
        Arc::new(LocalSourceTree::new(temp.path()).unwrap()),
        Arc::new(crate::external::BundledExternalCheckPackageProvider),
        shared_builder_audit_executor(),
    );
    runner
        .run_changeset(&ChangeSet::new(files))
        .await
        .unwrap()
        .into_iter()
        .flat_map(|result| result.findings)
        .collect()
}

#[tokio::test]
async fn committed_screenshots_rejects_added_docs_images() {
    for extension in ["png", "jpg", "jpeg", "gif", "webp", "PNG", "JpEg"] {
        let path = format!("tools/boss/app-macos/docs/screenshots/finding-decisions/before.{extension}");
        let findings = run_committed_screenshots_policy(&[(&path, ChangeKind::Added)]).await;
        assert_eq!(findings.len(), 1, "{path}: {findings:?}");
        let finding = &findings[0];
        assert_eq!(finding.severity, Severity::Error);
        assert_eq!(finding.location.as_ref().unwrap().path, Path::new(&path));
        let guidance = finding.remediations.join("\n");
        assert!(guidance.contains("Screenshots are not shown in the PR description"));
        assert!(guidance.contains("boss attach --caption \"<what it shows>\""));
        assert!(guidance.contains("mention the captions in the PR body"));
        assert!(guidance.contains("tools/boss/docs/designs/worker-screenshot-evidence-attachments.md"));
    }
}

#[tokio::test]
async fn committed_screenshots_allows_runtime_icon_assets() {
    let findings = run_committed_screenshots_policy(&[(
        "tools/boss/app-macos/Sources/Resources/TrekIcons/new-icon.png",
        ChangeKind::Added,
    )])
    .await;
    assert!(findings.is_empty(), "{findings:?}");
}

#[tokio::test]
async fn committed_screenshots_allows_changes_without_added_images() {
    let findings = run_committed_screenshots_policy(&[
        ("docs/design.md", ChangeKind::Added),
        ("src/lib.rs", ChangeKind::Modified),
        ("docs/existing.png", ChangeKind::Modified),
        ("docs/removed.jpg", ChangeKind::Deleted),
    ])
    .await;
    assert!(findings.is_empty(), "{findings:?}");
}

#[tokio::test]
async fn committed_screenshots_rejects_images_outside_the_exact_asset_root() {
    for path in [
        "capture.png",
        "docs/evidence/after.webp",
        "tools/boss/app-macos/Sources/Resources/TrekIcons-copy/icon.png",
        "tools/boss/app-macos/Sources/Resources/capture.png",
    ] {
        let findings = run_committed_screenshots_policy(&[(path, ChangeKind::Added)]).await;
        assert_eq!(findings.len(), 1, "{path}: {findings:?}");
        assert_eq!(findings[0].severity, Severity::Error);
    }
}
