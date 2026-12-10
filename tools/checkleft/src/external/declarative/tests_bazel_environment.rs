use super::*;
use crate::external::environment::prepare;

fn commands(root: &Path, launcher: &Path) -> Vec<(Command, Vec<String>)> {
    let binaries = BTreeMap::new();
    let context = CheckExecutionContext {
        repo_root: root,
        check_id: "lint/rust",
        deadline: CheckDeadline::new(5_000),
        environment: None,
        binaries: Some(&binaries),
    };
    let mut commands = Vec::new();
    let startup = vec![
        "--bazelrc=.ci.test.startup.bazelrc".to_owned(),
        "--max_idle_secs=60".to_owned(),
    ];
    let aspect_flags = vec!["--aspects=@x//:y.bzl%z".to_owned()];
    let targets = vec!["//a:b".to_owned()];
    for args in [
        aspect_query_args(&startup, "q".to_owned()),
        aspect_build_args(&startup, &aspect_flags, &[], &targets),
        aspect_cquery_args(&startup, &aspect_flags, &[], &targets),
    ] {
        commands.push((invocation_command(context, launcher, &args).unwrap(), startup.clone()));
    }
    for build in [true, false] {
        commands.push((
            resolve::bazel_resolve_command(root, launcher, "//:tool", build),
            super::super::ci_bazel_startup_flags(),
        ));
    }
    commands
}

#[test]
fn production_commands_preserve_environment_and_startup_flags() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join(".bazelversion"), "7.4.1\n").unwrap();
    for launcher in ["bazel", "bazelisk"] {
        for (mut command, expected) in commands(repo.path(), Path::new(launcher)) {
            // Control the child's inherited selector without mutating process globals.
            command.env_remove("USE_BAZEL_VERSION");
            let before: Vec<_> = command.get_args().map(|v| v.to_owned()).collect();
            let flags: Vec<std::ffi::OsString> = expected.into_iter().map(Into::into).collect();
            assert_eq!(&before[..flags.len()], flags.as_slice());
            assert!(["query", "build", "cquery"].iter().any(|v| before[flags.len()] == *v));
            let _home = prepare(&mut command).unwrap();
            assert_eq!(command.get_args().collect::<Vec<_>>(), before);
            let env: BTreeMap<_, _> = command.get_envs().collect();
            for key in [
                "PATH",
                "HOME",
                "LC_ALL",
                "LANG",
                "TZ",
                "XDG_CACHE_HOME",
                "BAZELISK_HOME",
            ] {
                assert!(!env.contains_key(std::ffi::OsStr::new(key)), "{key}");
            }
            assert_eq!(env.len(), 1);
            assert_eq!(
                env[std::ffi::OsStr::new("USE_BAZEL_VERSION")],
                Some(std::ffi::OsStr::new("7.4.1"))
            );
        }
    }
}

#[test]
fn external_tool_resolution_uses_a_dedicated_output_base_outside_ci() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
    let command = resolve::bazel_resolve_command(
        repo.path(),
        Path::new("bazel"),
        "@buildifier_prebuilt//:buildifier",
        true,
    );
    let args: Vec<_> = command.get_args().map(|v| v.to_string_lossy().into_owned()).collect();
    let ci_startup = std::env::var("CI_BAZEL_STARTUP_FLAGS").ok();
    if ci_startup.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        assert!(
            !args.iter().any(|a| a.starts_with("--output_base=")),
            "CI owns the daemon; got {args:?}"
        );
        return;
    }
    assert!(
        args.iter().any(|a| a.starts_with("--output_base=")),
        "external tool resolution must not share the workspace Bazel server; got {args:?}"
    );
    assert!(
        args.iter().any(|a| a == "--max_idle_secs=1800"),
        "dedicated output base must idle with the same cap as repobin; got {args:?}"
    );
    let main_repo = resolve::bazel_resolve_command(repo.path(), Path::new("bazel"), "//:tool", true);
    let main_args: Vec<_> = main_repo.get_args().map(|v| v.to_string_lossy().into_owned()).collect();
    assert!(
        main_args.iter().all(|a| !a.starts_with("--output_base=")),
        "main-repository labels stay on the workspace server; got {main_args:?}"
    );
}

#[test]
fn ci_flags_follow_the_subcommand_and_precede_other_flags() {
    let repo = tempfile::tempdir().unwrap();
    let ci = vec![
        "--config=ci-linux".to_owned(),
        "--experimental_disk_cache_gc_max_size=391G".to_owned(),
    ];
    for build in [true, false] {
        let command =
            resolve::bazel_resolve_command_with_ci_flags(repo.path(), Path::new("bazel"), "//:tool", build, &ci);
        let args: Vec<_> = command.get_args().map(|v| v.to_string_lossy().into_owned()).collect();
        let sub = args
            .iter()
            .position(|a| a == if build { "build" } else { "cquery" })
            .unwrap();
        assert_eq!(&args[sub + 1..sub + 3], ci.as_slice());
        assert_eq!(args[sub + 3], "--color=no");
        if build {
            assert!(
                args.iter().any(|a| a == "--remote_download_outputs=toplevel"),
                "tool-lookup build must materialize the binary; got {args:?}"
            );
        } else {
            assert!(
                args.iter().all(|a| !a.contains("remote_download_outputs")),
                "cquery does not read binaries from disk; got {args:?}"
            );
        }
    }

    let aspect = BazelAspectInvocation {
        aspect: "@x//:y.bzl%z".to_owned(),
        output_groups: vec!["g".to_owned()],
        build_flags: Vec::new(),
        artifact_format: ArtifactFormat::Json,
        test_rdeps_kinds: Vec::new(),
        owner_kinds: Vec::new(),
        exclude_testonly_kinds: Vec::new(),
    };
    let flags = aspect_invocation_flags(ci.clone(), &aspect);
    assert_eq!(&flags[..2], ci.as_slice());
    assert_eq!(flags[2], "--aspects=@x//:y.bzl%z");

    let startup = vec!["--output_base=/tmp/ob".to_owned()];
    let build_flags = vec!["--keep_going".to_owned(), "--nobuild".to_owned()];
    let targets = vec!["//a:b".to_owned()];
    for (sub, args) in [
        ("build", aspect_build_args(&startup, &flags, &build_flags, &targets)),
        ("cquery", aspect_cquery_args(&startup, &flags, &build_flags, &targets)),
    ] {
        assert_eq!(args[0], startup[0]);
        assert_eq!(args[1], sub);
        assert_eq!(&args[2..4], ci.as_slice());
        assert_eq!(args[4], "--aspects=@x//:y.bzl%z");
        assert_eq!(args[5], "--output_groups=g");
        assert_eq!(&args[6..8], build_flags.as_slice());
    }
}

#[test]
fn aspect_owner_query_defaults_to_unfiltered_same_pkg_rdeps() {
    let aspect = BazelAspectInvocation {
        aspect: "@x//:y.bzl%z".to_owned(),
        output_groups: vec!["g".to_owned()],
        build_flags: Vec::new(),
        artifact_format: ArtifactFormat::Json,
        test_rdeps_kinds: Vec::new(),
        owner_kinds: Vec::new(),
        exclude_testonly_kinds: Vec::new(),
    };
    let query = aspect_owner_query(&["tools/boss/engine/core/src/lib.rs".to_owned()], &aspect);
    assert_eq!(query, "same_pkg_direct_rdeps(set('tools/boss/engine/core/src/lib.rs'))");
}

#[test]
fn aspect_owner_query_restricts_kinds_and_drops_testonly_library_twins() {
    let aspect = BazelAspectInvocation {
        aspect: "@x//:y.bzl%z".to_owned(),
        output_groups: vec!["g".to_owned()],
        build_flags: Vec::new(),
        artifact_format: ArtifactFormat::Json,
        test_rdeps_kinds: vec!["rust_test".to_owned()],
        owner_kinds: vec![
            "rust_library".to_owned(),
            "rust_binary".to_owned(),
            "rust_test".to_owned(),
        ],
        exclude_testonly_kinds: vec!["rust_library".to_owned()],
    };
    let query = aspect_owner_query(&["tools/boss/engine/core/src/lib.rs".to_owned()], &aspect);
    let owners =
        "kind(\"rust_library|rust_binary|rust_test\", same_pkg_direct_rdeps(set('tools/boss/engine/core/src/lib.rs')))";
    assert_eq!(
        query,
        format!(
            "{owners} except (attr(testonly, 1, kind(\"rust_library\", same_pkg_direct_rdeps(set('tools/boss/engine/core/src/lib.rs')))) except same_pkg_direct_rdeps(set('tools/boss/engine/core/src/lib.rs') except labels(srcs, attr(testonly, 0, {owners}))))"
        )
    );
}

#[test]
fn aspect_owner_query_retains_testonly_only_and_mixed_owners() {
    let aspect = BazelAspectInvocation {
        aspect: "@x//:y.bzl%z".to_owned(),
        output_groups: vec!["g".to_owned()],
        build_flags: Vec::new(),
        artifact_format: ArtifactFormat::Json,
        test_rdeps_kinds: Vec::new(),
        owner_kinds: vec!["filegroup".to_owned()],
        exclude_testonly_kinds: vec!["filegroup".to_owned()],
    };
    let package = "//tools/checkleft/tests/fixtures/aspect_owners:";
    let query = aspect_owner_query(
        &[format!("{package}BUILD.bazel"), format!("{package}query.bzl")],
        &aspect,
    );
    // genquery evaluates this exact executor expression using real Bazel rules,
    // without launching a nested Bazel server from the test sandbox.
    use crate::external::test_support::{StagedPathKind, staged_path_from_runfiles};
    let read_fixture = |name| {
        let path = staged_path_from_runfiles(name, "owner query fixture", StagedPathKind::File)
            .expect("Bazel must stage owner query fixtures");
        std::fs::read_to_string(path).unwrap()
    };
    assert_eq!(query, read_fixture("CHECKLEFT_OWNER_QUERY").trim());
    let results = read_fixture("CHECKLEFT_OWNER_RESULTS");
    let targets: Vec<_> = results.lines().collect();
    assert_eq!(
        targets,
        [
            format!("{package}mixed"),
            format!("{package}production"),
            format!("{package}standalone"),
        ]
    );
}

#[test]
fn aspect_test_rdeps_query_covers_same_package_tests() {
    let query = aspect_test_rdeps_query(
        &["rust_test".to_owned()],
        &["//tools/boss/engine/core:runtime".to_owned()],
    );
    assert_eq!(
        query,
        "kind(\"rust_test\", same_pkg_direct_rdeps(set('//tools/boss/engine/core:runtime')))"
    );
}

#[test]
fn aspect_test_rdeps_query_joins_kinds_and_quotes_each_target() {
    let query = aspect_test_rdeps_query(
        &["rust_test".to_owned(), "rust_doc_test".to_owned()],
        &["//pkg:lib".to_owned(), "//pkg:bin".to_owned()],
    );
    assert_eq!(
        query,
        "kind(\"rust_test|rust_doc_test\", same_pkg_direct_rdeps(set('//pkg:lib' '//pkg:bin')))"
    );
    assert!(
        !query.contains("except attr(tags"),
        "test-rdep expansion must not drop tagged tests; got {query}"
    );
}

#[test]
fn target_query_is_one_expression_for_owners_and_their_test_targets() {
    let aspect = BazelAspectInvocation {
        aspect: "@x//:y.bzl%z".to_owned(),
        output_groups: vec!["g".to_owned()],
        build_flags: Vec::new(),
        artifact_format: ArtifactFormat::Json,
        test_rdeps_kinds: Vec::new(),
        owner_kinds: Vec::new(),
        exclude_testonly_kinds: Vec::new(),
    };
    let files = vec!["a/src/lib.rs".to_owned(), "b/src/it's.rs".to_owned()];
    // Without test kinds: just the rules that list the files. Quotes are
    // stripped from paths so one cannot close the quoted label early.
    assert_eq!(
        aspect_target_query(&files, &aspect, &[]),
        "same_pkg_direct_rdeps(set('a/src/lib.rs' 'b/src/its.rs'))"
    );
    // With test kinds: the owners plus the same-package targets of those kinds
    // that depend on them, in the same query rather than a second one.
    assert_eq!(
        aspect_target_query(&files[..1], &aspect, &["rust_test".to_owned(), "swift_test".to_owned()]),
        "let owners = same_pkg_direct_rdeps(set('a/src/lib.rs')) in \
         $owners + kind(\"rust_test|swift_test\", same_pkg_direct_rdeps($owners))"
    );
}

#[test]
fn conflicting_version_selectors_fail_with_actionable_error() {
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join(".bazelversion"), "7.4.1").unwrap();
    for version in ["latest", "", "8.0.0"] {
        for (mut command, _) in commands(repo.path(), Path::new("bazelisk")) {
            command.env("USE_BAZEL_VERSION", version);
            let error = prepare(&mut command).unwrap_err().to_string();
            assert!(error.contains("conflicts with repository Bazel pin 7.4.1"));
            assert!(error.contains("unset USE_BAZEL_VERSION"));
        }
    }
}

#[cfg(unix)]
#[test]
fn hostile_home_rc_cannot_override_workspace_pin_or_move_cache() {
    use std::os::unix::fs::PermissionsExt;
    let repo = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(".bazeliskrc"), "USE_BAZEL_VERSION=0.0.0-hostile\n").unwrap();
    std::fs::write(repo.path().join(".bazelversion"), "7.4.1\n").unwrap();
    let launcher = repo.path().join("bazelisk");
    // Model Bazelisk's env-over-rc selection and default HOME-based cache.
    std::fs::write(&launcher, "#!/bin/sh\nversion=$USE_BAZEL_VERSION\nif [ -z \"$version\" ]; then . \"$HOME/.bazeliskrc\"; version=$USE_BAZEL_VERSION; fi\nprintf '%s\\n%s\\n' \"$version\" \"$HOME/.cache/bazelisk\"\n").unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    let baseline = Command::new(&launcher)
        .env("HOME", home.path())
        .env_remove("USE_BAZEL_VERSION")
        .output()
        .unwrap();
    assert!(baseline.status.success());
    assert_eq!(
        String::from_utf8(baseline.stdout).unwrap(),
        format!("0.0.0-hostile\n{}/.cache/bazelisk\n", home.path().display())
    );
    for pin in ["7.4.1", "8.0.0"] {
        if pin == "8.0.0" {
            std::fs::write(
                repo.path().join(".bazeliskrc"),
                "# workspace wins\nUSE_BAZEL_VERSION=8.0.0\n",
            )
            .unwrap();
        }
        for (mut command, _) in commands(repo.path(), &launcher) {
            command.env("HOME", home.path()).env_remove("USE_BAZEL_VERSION");
            let _isolated_home = prepare(&mut command).unwrap();
            let output = command.output().unwrap();
            assert!(output.status.success());
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("{pin}\n{}/.cache/bazelisk\n", home.path().display())
            );
        }
    }
}

#[test]
fn clippy_manifest_preserves_ci_configuration_for_build_and_lookup() {
    // Artifact discovery and the aspect build must agree on their configuration.
    let package = crate::external::parse_declarative_check_manifest(include_str!("../../../checks/lint/rust.yaml"))
        .expect("lint/rust manifest must parse");
    let crate::external::ExternalCheckPackageImplementation::Declarative(package) = package.implementation else {
        panic!("expected declarative Clippy package");
    };
    let InvocationKind::BazelAspect(spec) = &package.invocations[0].kind else {
        panic!("expected Clippy aspect");
    };
    // Linting and artifact lookup must receive CI's step flags unmodified, so
    // the manifest never adds a configuration change of its own.
    let cases = [
        (
            vec![
                "--compilation_mode=fastbuild".to_owned(),
                "--@rules_rust//rust/settings:pipelined_compilation=true".to_owned(),
                "--experimental_disk_cache_gc_max_size=29G".to_owned(),
            ],
            "--compilation_mode=fastbuild",
            Some("--@rules_rust//rust/settings:pipelined_compilation=true"),
        ),
        (
            vec![
                "--compilation_mode=opt".to_owned(),
                "--experimental_disk_cache_gc_max_size=29G".to_owned(),
            ],
            "--compilation_mode=opt",
            None,
        ),
    ];
    let targets = vec!["//example:lib".to_owned()];
    for (ci_flags, expected_mode, expected_pipelined) in cases {
        let flags = aspect_invocation_flags(ci_flags.clone(), spec);
        for args in [
            aspect_build_args(&[], &flags, &spec.build_flags, &targets),
            aspect_cquery_args(&[], &flags, &spec.build_flags, &targets),
        ] {
            assert_eq!(&args[1..=ci_flags.len()], ci_flags.as_slice());
            assert_eq!(
                args.iter()
                    .rev()
                    .find(|arg| arg.starts_with("--compilation_mode="))
                    .map(String::as_str),
                Some(expected_mode),
                "linting and artifact lookup must retain the step's compilation mode"
            );
            assert_eq!(
                args.iter()
                    .rev()
                    .find(|arg| arg.starts_with("--@rules_rust//rust/settings:pipelined_compilation="))
                    .map(String::as_str),
                expected_pipelined,
                "linting and artifact lookup must retain the step's pipelining setting"
            );
        }
    }
}
