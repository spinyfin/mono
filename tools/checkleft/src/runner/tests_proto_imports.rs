// `proto/breaking` over imported files, through the real wasm host: what the
// check can see is decided by the host, so it can only be tested here.

/// Current files on disk, base content from a map.
struct RevisionedTree {
    current: LocalSourceTree,
    base: std::collections::HashMap<PathBuf, String>,
}

impl SourceTree for RevisionedTree {
    fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        self.current.read_file(path)
    }

    fn read_file_versioned(&self, path: &Path, version: crate::input::TreeVersion) -> Result<Vec<u8>> {
        match version {
            crate::input::TreeVersion::Current => self.current.read_file(path),
            crate::input::TreeVersion::Base => match self.base.get(path) {
                Some(content) => Ok(content.clone().into_bytes()),
                None => anyhow::bail!("no such path at the base revision"),
            },
        }
    }

    fn exists(&self, path: &Path) -> bool {
        self.current.exists(path)
    }
    fn list_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        self.current.list_dir(path)
    }
    fn glob(&self, pattern: &str) -> Result<Vec<PathBuf>> {
        self.current.glob(pattern)
    }
}

const COMMON: &str = "syntax = \"proto3\"; package p; message Cursor {} message Reset {}";
const FACADE: &str = "syntax = \"proto3\"; package p; import public \"p/common.proto\";";
const BOARD: &str = "syntax = \"proto3\"; package p; import \"p/facade.proto\"; message Board { Cursor cursor = 1; }";

/// Change `api/p/board.proto` from [`BOARD`] to `new`, with its imports
/// unchanged, under a check instance including `include`.
async fn findings(new: &str, include: &str) -> Vec<String> {
    let temp = tempdir().unwrap();
    fs::create_dir_all(temp.path().join("api/p")).unwrap();
    fs::write(
        temp.path().join("CHECKS.yaml"),
        format!("checks:\n  - id: proto/breaking\n    include: [\"{include}\"]\n"),
    )
    .unwrap();
    let mut base = std::collections::HashMap::new();
    for (path, old, current) in [
        ("api/p/common.proto", COMMON, COMMON),
        ("api/p/facade.proto", FACADE, FACADE),
        ("api/p/board.proto", BOARD, new),
    ] {
        fs::write(temp.path().join(path), current).unwrap();
        base.insert(PathBuf::from(path), old.to_owned());
    }
    let tree = RevisionedTree {
        current: LocalSourceTree::new(temp.path()).unwrap(),
        base,
    };
    let runner = Runner::with_external(
        Arc::new(CheckRegistry::new()),
        Arc::new(ConfigResolver::new(temp.path()).unwrap()),
        Arc::new(tree),
        Arc::new(crate::external::BundledExternalCheckPackageProvider),
        shared_builder_audit_executor(),
    );
    let changeset = ChangeSet::new(vec![ChangedFile {
        path: "api/p/board.proto".into(),
        kind: ChangeKind::Modified,
        old_path: None,
    }]);
    let results = runner.run_changeset(&changeset).await.unwrap();
    results
        .iter()
        .flat_map(|result| result.findings.iter().map(|finding| finding.message.clone()))
        .collect()
}

#[tokio::test]
async fn unchanged_imports_are_read_through_the_wasm_host() {
    let added = BOARD.replace("cursor = 1;", "cursor = 1; optional string note = 2;");
    let found = findings(&added, "api/**").await;
    assert!(found.is_empty(), "{found:?}");

    let repointed = BOARD.replace("Cursor cursor", "Reset cursor");
    let found = findings(&repointed, "api/**").await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("changed type from `.p.Cursor` to `.p.Reset`"));
}

#[tokio::test]
async fn an_import_outside_the_check_scope_is_not_readable() {
    let found = findings(BOARD, "api/p/{board,facade}.proto").await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("cannot resolve type `Cursor`"), "{found:?}");
    assert!(found[0].contains("not available: `p/common.proto`"), "{found:?}");
}

#[tokio::test]
async fn an_import_disabled_or_excluded_by_nested_checks_is_not_readable() {
    let disabled_child = "checks:\n  - id: proto/breaking\n    enabled: false\n";
    let excluded_child = "checks:\n  - id: proto/breaking\n    exclude: [\"common.proto\"]\n";
    for child_config in [disabled_child, excluded_child] {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join("api/shared")).unwrap();
        fs::write(
            temp.path().join("CHECKS.yaml"),
            "checks:\n  - id: proto/breaking\n    include: [\"api/**\"]\n",
        )
        .unwrap();
        fs::write(temp.path().join("api/shared/CHECKS.yaml"), child_config).unwrap();
        let board =
            "syntax = \"proto3\"; package p; import \"shared/common.proto\"; message Board { Cursor cursor = 1; }";
        let mut base = std::collections::HashMap::new();
        for (path, content) in [("api/shared/common.proto", COMMON), ("api/board.proto", board)] {
            fs::write(temp.path().join(path), content).unwrap();
            base.insert(PathBuf::from(path), content.to_owned());
        }
        let tree = RevisionedTree {
            current: LocalSourceTree::new(temp.path()).unwrap(),
            base,
        };
        let runner = Runner::with_external(
            Arc::new(CheckRegistry::new()),
            Arc::new(ConfigResolver::new(temp.path()).unwrap()),
            Arc::new(tree),
            Arc::new(crate::external::BundledExternalCheckPackageProvider),
            shared_builder_audit_executor(),
        );
        let changeset = ChangeSet::new(vec![ChangedFile {
            path: "api/board.proto".into(),
            kind: ChangeKind::Modified,
            old_path: None,
        }]);
        let results = runner.run_changeset(&changeset).await.unwrap();
        let found: Vec<String> = results
            .iter()
            .flat_map(|result| result.findings.iter().map(|finding| finding.message.clone()))
            .collect();
        assert_eq!(found.len(), 1, "{child_config}: {found:?}");
        assert!(found[0].contains("cannot resolve type `Cursor`"), "{found:?}");
        assert!(found[0].contains("not available: `shared/common.proto`"), "{found:?}");
    }
}

#[tokio::test]
async fn facade_changing_import_public_fails_without_changing_consumer() {
    let temp = tempdir().unwrap();
    fs::create_dir_all(temp.path().join("api/p/v1")).unwrap();
    fs::write(
        temp.path().join("CHECKS.yaml"),
        "checks:\n  - id: proto/breaking\n    include: [\"api/**\"]\n",
    )
    .unwrap();
    let old_common = "syntax = \"proto3\"; package p; message Cursor {}";
    let new_common = "syntax = \"proto3\"; package p.v1; message Cursor {}";
    let old_facade = "syntax = \"proto3\"; package p.v1; import public \"p/old.proto\";";
    let new_facade = "syntax = \"proto3\"; package p.v1; import public \"p/v1/new.proto\";";
    let board = "syntax = \"proto3\"; package p.v1; import \"p/v1/facade.proto\"; message Board { Cursor cursor = 1; }";
    let mut base = std::collections::HashMap::new();
    for (path, old, current) in [
        ("api/p/old.proto", old_common, old_common),
        ("api/p/v1/new.proto", new_common, new_common),
        ("api/p/v1/facade.proto", old_facade, new_facade),
        ("api/p/v1/board.proto", board, board),
    ] {
        fs::write(temp.path().join(path), current).unwrap();
        base.insert(PathBuf::from(path), old.to_owned());
    }
    let tree = RevisionedTree {
        current: LocalSourceTree::new(temp.path()).unwrap(),
        base,
    };
    let runner = Runner::with_external(
        Arc::new(CheckRegistry::new()),
        Arc::new(ConfigResolver::new(temp.path()).unwrap()),
        Arc::new(tree),
        Arc::new(crate::external::BundledExternalCheckPackageProvider),
        shared_builder_audit_executor(),
    );
    let changeset = ChangeSet::new(vec![ChangedFile {
        path: "api/p/v1/facade.proto".into(),
        kind: ChangeKind::Modified,
        old_path: None,
    }]);
    let results = runner.run_changeset(&changeset).await.unwrap();
    let found: Vec<String> = results
        .iter()
        .flat_map(|result| result.findings.iter().map(|finding| finding.message.clone()))
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("`.p.Cursor`"), "{found:?}");
    assert!(found[0].contains("no longer re-exported"), "{found:?}");
}
