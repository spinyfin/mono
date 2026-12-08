//! Tests for the `bazel_aspect` invocation kind.

use std::path::Path;

use serde_json::Value;

use crate::external::{ExternalCheckPackageImplementation, parse_declarative_check_manifest};
use crate::output::Severity;

use super::{ArtifactFormat, ExitOutcome, ExternalCheckDeclarativePackage, Invocation, InvocationKind};

const CLIPPY_MANIFEST: &str = include_str!("../../../checks/lint/rust.yaml");

fn parse_clippy_package() -> ExternalCheckDeclarativePackage {
    let package = parse_declarative_check_manifest(CLIPPY_MANIFEST).expect("lint/rust manifest must parse");
    assert_eq!(package.id, "lint/rust");
    match package.implementation {
        ExternalCheckPackageImplementation::Declarative(declarative) => declarative,
        other => panic!("expected declarative implementation, got {other:?}"),
    }
}

fn aspect(invocation: &Invocation) -> &super::BazelAspectInvocation {
    match &invocation.kind {
        InvocationKind::BazelAspect(aspect) => aspect,
        other => panic!("expected bazel_aspect invocation, got {other:?}"),
    }
}

#[test]
fn clippy_manifest_parses_as_bazel_aspect() {
    let package = parse_clippy_package();
    assert_eq!(package.invocations.len(), 1);
    let invocation = &package.invocations[0];
    assert_eq!(invocation.id, "clippy");
    let spec = aspect(invocation);
    assert_eq!(spec.aspect, "@rules_rust//rust:defs.bzl%rust_clippy_aspect");
    assert_eq!(spec.output_groups, vec!["clippy_checks".to_owned()]);
    assert_eq!(spec.artifact_format, ArtifactFormat::JsonLines);
    // capture_clippy_output is load-bearing: without it the build FAILS on
    // violations instead of writing them to the artifact.
    assert!(
        spec.build_flags
            .iter()
            .any(|f| f.contains("capture_clippy_output=true")),
        "clippy aspect must capture output; got {:?}",
        spec.build_flags
    );
    assert!(
        spec.build_flags.iter().any(|f| f.contains("clippy_error_format=json")),
        "clippy aspect must emit json diagnostics; got {:?}",
        spec.build_flags
    );
    assert_eq!(
        spec.build_flags,
        [
            "--@rules_rust//rust/settings:capture_clippy_output=true",
            "--@rules_rust//rust/settings:clippy_error_format=json",
            "--@rules_rust//rust/settings:clippy_flags={{severity_deny_flag}}",
            r#"--remote_download_regex=.*\.clippy\.out$"#,
        ],
        "Clippy must inherit compilation mode and pipelining from ordinary builds"
    );
    assert!(
        spec.build_flags
            .iter()
            .any(|f| f == r#"--remote_download_regex=.*\.clippy\.out$"#),
        "clippy must download *.clippy.out under the workspace minimal default; got {:?}",
        spec.build_flags
    );
    // A clippy-clean build exits 0 and we read (possibly empty) artifacts.
    assert_eq!(invocation.exit.classify(Some(0)), ExitOutcome::Findings);
    assert_eq!(invocation.exit.classify(Some(1)), ExitOutcome::Error);
    // bazel_aspect packages need no binaries: bazel runs the tool.
    assert!(package.needs.is_empty());
    // test_rdeps_kinds must be ["rust_test"]: without it, #[cfg(test)] modules are
    // not covered because the lib/binary targets don't compile with --cfg test.
    assert_eq!(
        spec.test_rdeps_kinds,
        vec!["rust_test".to_owned()],
        "lint/rust must set test_rdeps_kinds: [\"rust_test\"] to cover #[cfg(test)] modules"
    );
    assert_eq!(
        spec.owner_kinds,
        vec![
            "rust_library".to_owned(),
            "rust_binary".to_owned(),
            "rust_proc_macro".to_owned(),
            "rust_shared_library".to_owned(),
            "rust_static_library".to_owned(),
            "rust_test".to_owned(),
        ],
        "lint/rust must restrict owners to rust compile rules"
    );
    assert_eq!(
        spec.exclude_testonly_kinds,
        vec!["rust_library".to_owned()],
        "lint/rust must drop testonly rust_library twins that recompile production srcs"
    );
}

#[test]
fn bazel_aspect_test_rdeps_kinds_defaults_to_empty() {
    // A bazel_aspect invocation without test_rdeps_kinds must default to empty,
    // so no test-rdep extension occurs for aspect checks that don't need it.
    let manifest = r#"
id: test/aspect
mode: declarative
runtime: declarative-v1
api_version: v1
applies_to: ["**/*.rs"]
invocations:
  - id: check
    kind: bazel_aspect
    aspect: "@some//rule:defs.bzl%some_aspect"
    output_groups: [results]
    artifact_format: json
    exit:
      "0": findings
      default: error
    transform:
      kind: passthrough
"#;
    let package = parse_declarative_check_manifest(manifest).expect("manifest must parse");
    match package.implementation {
        ExternalCheckPackageImplementation::Declarative(d) => {
            let spec = aspect(&d.invocations[0]);
            assert!(
                spec.test_rdeps_kinds.is_empty(),
                "test_rdeps_kinds must default to empty; got {:?}",
                spec.test_rdeps_kinds
            );
            assert!(
                spec.owner_kinds.is_empty(),
                "owner_kinds must default to empty; got {:?}",
                spec.owner_kinds
            );
            assert!(
                spec.exclude_testonly_kinds.is_empty(),
                "exclude_testonly_kinds must default to empty; got {:?}",
                spec.exclude_testonly_kinds
            );
        }
        other => panic!("expected declarative, got {other:?}"),
    }
}

#[test]
fn bazel_aspect_test_rdeps_kinds_rejected_on_tool_invocation() {
    let manifest = r#"
id: test/tool
mode: declarative
runtime: declarative-v1
api_version: v1
applies_to: ["**/*.rs"]
needs:
  mytool:
    default:
      path: /usr/bin/mytool
invocations:
  - id: run
    run: mytool
    mode: batch
    args: ["{{files}}"]
    test_rdeps_kinds: ["rust_test"]
    owner_kinds: ["rust_library"]
    exclude_testonly_kinds: ["rust_library"]
    exit:
      "0": ok
      default: error
    transform:
      kind: passthrough
"#;
    let err = parse_declarative_check_manifest(manifest).unwrap_err();
    let message = err.to_string();
    assert!(
        message.contains("test_rdeps_kinds")
            || message.contains("owner_kinds")
            || message.contains("exclude_testonly_kinds"),
        "error should name a rejected bazel_aspect-only field: {err:#}"
    );
}

#[test]
fn bazel_aspect_non_rust_test_rdeps_kinds_flows_through_to_query() {
    // Verify the generalization: a non-rust aspect with test_rdeps_kinds: ["swift_test"]
    // stores the configured kind in the parsed spec unchanged — no rust hardcoding.
    let manifest = r#"
id: test/swift-aspect
mode: declarative
runtime: declarative-v1
api_version: v1
applies_to: ["**/*.swift"]
invocations:
  - id: check
    kind: bazel_aspect
    aspect: "@build_bazel_rules_swift//swift:swift.bzl%swift_lint_aspect"
    output_groups: [lint_results]
    artifact_format: json
    test_rdeps_kinds: ["swift_test"]
    owner_kinds: ["swift_library", "swift_test"]
    exclude_testonly_kinds: ["swift_library"]
    exit:
      "0": findings
      default: error
    transform:
      kind: passthrough
"#;
    let package = parse_declarative_check_manifest(manifest).expect("manifest must parse");
    match package.implementation {
        ExternalCheckPackageImplementation::Declarative(d) => {
            let spec = aspect(&d.invocations[0]);
            assert_eq!(
                spec.test_rdeps_kinds,
                vec!["swift_test".to_owned()],
                "configured non-rust kind must be stored as-is; no rust hardcoding"
            );
            assert_eq!(
                spec.owner_kinds,
                vec!["swift_library".to_owned(), "swift_test".to_owned()],
                "owner_kinds must be stored as-is; no rust hardcoding"
            );
            assert_eq!(
                spec.exclude_testonly_kinds,
                vec!["swift_library".to_owned()],
                "exclude_testonly_kinds must be stored as-is; no rust hardcoding"
            );
        }
        other => panic!("expected declarative, got {other:?}"),
    }
}

#[test]
fn clippy_transform_projects_diagnostics_and_skips_summary_rows() {
    let package = parse_clippy_package();
    let invocation = &package.invocations[0];

    // Two real diagnostics + the trailing "warnings emitted" summary row (null
    // code, no spans), as produced by clippy_error_format=json.
    let jsonl = br#"{"$message_type":"diagnostic","message":"unneeded `return` statement","code":{"code":"clippy::needless_return"},"level":"warning","spans":[{"file_name":"lib/rust/git_utils/src/gh_cli.rs","line_start":132,"column_start":5}]}
{"$message_type":"diagnostic","message":"equality checks against true are unnecessary","code":{"code":"clippy::bool_comparison"},"level":"warning","spans":[{"file_name":"lib/rust/git_utils/src/gh_cli.rs","line_start":131,"column_start":8}]}
{"$message_type":"diagnostic","message":"2 warnings emitted","code":null,"level":"warning","spans":[]}"#;

    let document = super::executor::jsonl_to_array(jsonl).expect("valid jsonl");
    let findings = invocation
        .transform
        .apply(&document, Some(0), None, None)
        .expect("transform must project diagnostics");

    assert_eq!(findings.len(), 2, "summary row must be skipped: {findings:?}");
    let first = &findings[0];
    let location = first.location.as_ref().expect("diagnostic finding has a location");
    assert_eq!(location.path, Path::new("lib/rust/git_utils/src/gh_cli.rs"));
    assert_eq!(location.line, Some(132));
    assert_eq!(location.column, Some(5));
    assert!(first.message.contains("clippy::needless_return"));
    assert!(first.message.contains("unneeded `return` statement"));
    assert_eq!(first.severity, Severity::Warning);
    assert!(
        first
            .remediations
            .iter()
            .any(|r| r.contains("#[allow(clippy::needless_return)]")),
        "remediation should name the lint: {:?}",
        first.remediations
    );
}

#[test]
fn jsonl_to_array_rejects_invalid_lines_and_skips_blanks() {
    let array = super::executor::jsonl_to_array(b"{\"a\":1}\n\n{\"b\":2}\n").expect("valid jsonl");
    let value: Value = serde_json::from_slice(&array).unwrap();
    assert_eq!(value.as_array().map(Vec::len), Some(2));

    let err = super::executor::jsonl_to_array(b"{\"a\":1}\nnot-json\n").unwrap_err();
    assert!(
        err.to_string().contains("line 2"),
        "error should name the line: {err:#}"
    );
}

/// A trimmed build event stream as Bazel 9 writes it for a clippy aspect build
/// of one library and its test target. Events that carry no output files
/// (`started`, `progress`, the plain target completions) are kept so the parser
/// is exercised against the real mix, not only the events it wants.
const CLIPPY_BUILD_EVENTS: &str = r#"
{"id":{"started":{}},"started":{"uuid":"a7a0bf46"}}
{"id":{"progress":{}},"progress":{}}
{"id":{"targetCompleted":{"label":"//lib/a:a","configuration":{"id":"db72"}}},"completed":{"success":true}}
{"id":{"namedSet":{"id":"0"}},"namedSetOfFiles":{"files":[{"name":"lib/a/a_test.clippy.out","uri":"bytestream://cache/blobs/e3b0/0","pathPrefix":["bazel-out","darwin_arm64-fastbuild","bin"],"digest":"e3b0"}]}}
{"id":{"targetCompleted":{"label":"//lib/a:a_test","aspect":"@@rules_rust+//rust/private:clippy.bzl%rust_clippy_aspect","configuration":{"id":"a0f8"}}},"completed":{"success":true,"outputGroup":[{"name":"clippy_checks","fileSets":[{"id":"0"}]}]}}
{"id":{"namedSet":{"id":"1"}},"namedSetOfFiles":{"files":[{"name":"lib/a/a.clippy.out","uri":"file:///out/bin/lib/a/a.clippy.out","pathPrefix":["bazel-out","darwin_arm64-fastbuild","bin"]}]}}
{"id":{"targetCompleted":{"label":"//lib/a:a","aspect":"@@rules_rust+//rust/private:clippy.bzl%rust_clippy_aspect","configuration":{"id":"db72"}}},"completed":{"success":true,"outputGroup":[{"name":"clippy_checks","fileSets":[{"id":"1"}]}]}}
{"id":{"buildFinished":{}},"finished":{"exitCode":{"name":"SUCCESS"}}}
"#;

fn groups(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn build_events_name_the_files_each_requested_output_group_produced() {
    let files = super::executor::output_group_files_from_build_events(CLIPPY_BUILD_EVENTS, &groups(&["clippy_checks"]))
        .expect("stream parses");
    // The same workspace-relative form `cquery --output=files` prints, sorted.
    assert_eq!(
        files,
        vec![
            "bazel-out/darwin_arm64-fastbuild/bin/lib/a/a.clippy.out".to_owned(),
            "bazel-out/darwin_arm64-fastbuild/bin/lib/a/a_test.clippy.out".to_owned(),
        ]
    );
}

#[test]
fn build_events_ignore_output_groups_that_were_not_requested() {
    let files = super::executor::output_group_files_from_build_events(CLIPPY_BUILD_EVENTS, &groups(&["default"]))
        .expect("stream parses");
    assert!(files.is_empty(), "got {files:?}");
}

#[test]
fn build_events_follow_nested_file_sets_and_report_each_file_once() {
    // Bazel shares file sets between targets: set 2 nests set 1, and two
    // completions reference overlapping sets.
    let events = r#"
{"id":{"namedSet":{"id":"1"}},"namedSetOfFiles":{"files":[{"name":"p/shared.out","pathPrefix":["bazel-out","cfg","bin"]}]}}
{"id":{"namedSet":{"id":"2"}},"namedSetOfFiles":{"files":[{"name":"p/own.out","pathPrefix":["bazel-out","cfg","bin"]}],"fileSets":[{"id":"1"}]}}
{"id":{"targetCompleted":{"label":"//p:a","aspect":"x"}},"completed":{"success":true,"outputGroup":[{"name":"g","fileSets":[{"id":"2"}]}]}}
{"id":{"targetCompleted":{"label":"//p:b","aspect":"x"}},"completed":{"success":true,"outputGroup":[{"name":"g","fileSets":[{"id":"1"}]}]}}
"#;
    let files = super::executor::output_group_files_from_build_events(events, &groups(&["g"])).expect("stream parses");
    assert_eq!(
        files,
        vec![
            "bazel-out/cfg/bin/p/own.out".to_owned(),
            "bazel-out/cfg/bin/p/shared.out".to_owned()
        ]
    );
}

#[test]
fn unusable_build_events_are_an_error_not_an_empty_artifact_list() {
    // Each of these must fail so the caller falls back to asking Bazel, instead
    // of reading "no artifacts" as "no findings".
    let empty = super::executor::output_group_files_from_build_events("\n", &groups(&["g"])).unwrap_err();
    assert!(empty.to_string().contains("no events"), "{empty:#}");

    let not_json =
        super::executor::output_group_files_from_build_events("{\"id\":{}}\nnot-json\n", &groups(&["g"])).unwrap_err();
    assert!(not_json.to_string().contains("line 2"), "{not_json:#}");

    let dangling = r#"{"id":{"targetCompleted":{"label":"//p:a"}},"completed":{"outputGroup":[{"name":"g","fileSets":[{"id":"7"}]}]}}"#;
    let dangling = super::executor::output_group_files_from_build_events(dangling, &groups(&["g"])).unwrap_err();
    assert!(dangling.to_string().contains("file set `7`"), "{dangling:#}");
}

#[test]
fn build_events_list_files_a_group_carries_inline() {
    let events = r#"
{"id":{"targetCompleted":{"label":"//p:a","aspect":"x"}},"completed":{"success":true,"outputGroup":[{"name":"g","inlineFiles":[{"name":"p/a.out","pathPrefix":["bazel-out","cfg","bin"]}]},{"name":"other","inlineFiles":[{"name":"p/ignored.out","pathPrefix":["bazel-out","cfg","bin"]}]}]}}
"#;
    let files = super::executor::output_group_files_from_build_events(events, &groups(&["g"])).expect("stream parses");
    assert_eq!(files, vec!["bazel-out/cfg/bin/p/a.out".to_owned()]);
}

#[test]
fn a_stream_without_target_completions_is_an_error() {
    let events = r#"{"id":{"started":{}},"started":{}}
{"id":{"buildFinished":{}},"finished":{}}
"#;
    let err = super::executor::output_group_files_from_build_events(events, &groups(&["g"])).unwrap_err();
    assert!(err.to_string().contains("no target completion events"), "{err:#}");
}

/// What the stand-in launcher does.
#[cfg(unix)]
struct FakeBazel {
    /// Write a build event stream naming the artifact on `build`.
    writes_build_events: bool,
    /// Reject the combined owners-plus-tests query.
    rejects_combined_query: bool,
}

#[cfg(unix)]
struct AspectRun {
    findings: Vec<crate::output::Finding>,
    /// One line per Bazel command: the subcommand, then its arguments.
    commands: Vec<String>,
}

/// Run the real `bazel_aspect` command sequence for `lint/rust` against a
/// stand-in `bazel` that logs its commands and produces one clippy artifact.
#[cfg(unix)]
fn run_aspect_against_fake_bazel(fake: &FakeBazel) -> AspectRun {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempfile::tempdir().unwrap();
    let artifact_dir = repo.path().join("bazel-out/cfg/bin/pkg");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    std::fs::write(
        artifact_dir.join("lib.clippy.out"),
        r#"{"$message_type":"diagnostic","message":"unneeded `return` statement","code":{"code":"clippy::needless_return"},"level":"warning","spans":[{"file_name":"pkg/lib.rs","line_start":3,"column_start":5}]}"#,
    )
    .unwrap();
    let log = repo.path().join("bazel.log");
    let events = r#"{"id":{"targetCompleted":{"label":"//pkg:lib","aspect":"x"}},"completed":{"success":true,"outputGroup":[{"name":"clippy_checks","fileSets":[{"id":"0"}]}]}}
{"id":{"namedSet":{"id":"0"}},"namedSetOfFiles":{"files":[{"name":"pkg/lib.clippy.out","pathPrefix":["bazel-out","cfg","bin"]}]}}"#;
    // The build event file is written only when `build` is given a path for it.
    let script = format!(
        r#"#!/bin/sh
sub=
bep=
for a in "$@"; do
  case "$a" in
    query|build|cquery) [ -z "$sub" ] && sub=$a;;
    --build_event_json_file=*) bep=${{a#*=}};;
  esac
done
echo "$sub $*" >> '{log}'
case "$sub" in
  query)
    if {rejects}; then
      case "$*" in *"let owners"*) echo 'rejected' >&2; exit 2;; esac
    fi
    echo '//pkg:lib'
    ;;
  build)
    if {writes} && [ -n "$bep" ]; then
      cat > "$bep" <<'EVENTS'
{events}
EVENTS
    fi
    ;;
  cquery) echo 'bazel-out/cfg/bin/pkg/lib.clippy.out';;
esac
exit 0
"#,
        log = log.display(),
        rejects = fake.rejects_combined_query,
        writes = fake.writes_build_events,
        events = events,
    );
    let launcher = repo.path().join("bazel");
    std::fs::write(&launcher, script).unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();

    let package = parse_clippy_package();
    let invocation = &package.invocations[0];
    let findings = super::executor::run_bazel_aspect_with_launcher(
        &launcher,
        repo.path(),
        invocation,
        aspect(invocation),
        &["pkg/lib.rs".to_owned()],
        Some(Severity::Error),
    )
    .expect("aspect invocation runs");
    let commands = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    AspectRun { findings, commands }
}

#[cfg(unix)]
fn subcommands(run: &AspectRun) -> Vec<&str> {
    run.commands
        .iter()
        .map(|line| line.split_whitespace().next().unwrap())
        .collect()
}

#[cfg(unix)]
#[test]
fn aspect_artifacts_come_from_the_build_event_stream_without_a_cquery() {
    let run = run_aspect_against_fake_bazel(&FakeBazel {
        writes_build_events: true,
        rejects_combined_query: false,
    });
    assert_eq!(subcommands(&run), ["query", "build"], "{:?}", run.commands);
    assert!(
        run.commands[1].contains("--build_event_json_file="),
        "the build must write its event stream: {}",
        run.commands[1]
    );
    assert!(run.commands[1].contains("//pkg:lib"), "{}", run.commands[1]);
    assert_eq!(run.findings.len(), 1, "{:?}", run.findings);
}

#[cfg(unix)]
#[test]
fn aspect_artifacts_fall_back_to_cquery_when_the_build_wrote_no_events() {
    let run = run_aspect_against_fake_bazel(&FakeBazel {
        writes_build_events: false,
        rejects_combined_query: false,
    });
    assert_eq!(subcommands(&run), ["query", "build", "cquery"], "{:?}", run.commands);
    assert!(run.commands[2].contains("--output=files"), "{}", run.commands[2]);
    assert!(run.commands[2].contains("set(//pkg:lib)"), "{}", run.commands[2]);
    assert_eq!(run.findings.len(), 1, "{:?}", run.findings);
}

#[cfg(unix)]
#[test]
fn aspect_owner_targets_are_linted_when_the_combined_query_is_rejected() {
    let run = run_aspect_against_fake_bazel(&FakeBazel {
        writes_build_events: true,
        rejects_combined_query: true,
    });
    assert_eq!(subcommands(&run), ["query", "query", "build"], "{:?}", run.commands);
    assert!(run.commands[0].contains("let owners"), "{}", run.commands[0]);
    assert!(!run.commands[1].contains("let owners"), "{}", run.commands[1]);
    assert!(run.commands[1].contains("kind(\"rust_library"), "{}", run.commands[1]);
    assert!(run.commands[2].contains("//pkg:lib"), "{}", run.commands[2]);
    assert_eq!(run.findings.len(), 1, "{:?}", run.findings);
}

#[test]
fn bazel_aspect_invocation_rejects_tool_fields() {
    let manifest = r#"
id: bad
mode: declarative
runtime: declarative-v1
api_version: v1
applies_to: ["**/*.rs"]
invocations:
  - id: bad
    kind: bazel_aspect
    aspect: "@x//:y.bzl%z"
    output_groups: [g]
    run: sometool
    exit: {"0": findings, default: error}
    transform: {kind: passthrough}
"#;
    let err = parse_declarative_check_manifest(manifest).unwrap_err();
    assert!(err.to_string().contains("must not set `run`"), "got: {err:#}");
}

#[test]
fn bazel_aspect_invocation_requires_aspect_and_output_groups() {
    let manifest = r#"
id: bad
mode: declarative
runtime: declarative-v1
api_version: v1
applies_to: ["**/*.rs"]
invocations:
  - id: bad
    kind: bazel_aspect
    output_groups: [g]
    exit: {"0": findings, default: error}
    transform: {kind: passthrough}
"#;
    let err = parse_declarative_check_manifest(manifest).unwrap_err();
    assert!(err.to_string().contains("must set `aspect`"), "got: {err:#}");

    let manifest = r#"
id: bad
mode: declarative
runtime: declarative-v1
api_version: v1
applies_to: ["**/*.rs"]
invocations:
  - id: bad
    kind: bazel_aspect
    aspect: "@x//:y.bzl%z"
    exit: {"0": findings, default: error}
    transform: {kind: passthrough}
"#;
    let err = parse_declarative_check_manifest(manifest).unwrap_err();
    assert!(err.to_string().contains("non-empty `output_groups`"), "got: {err:#}");
}

#[test]
fn tool_invocation_rejects_bazel_aspect_fields() {
    let manifest = r#"
id: bad
mode: declarative
runtime: declarative-v1
api_version: v1
applies_to: ["**/*.rs"]
needs:
  t:
    default: {path: t}
invocations:
  - id: bad
    run: t
    mode: batch
    args: ["{{files}}"]
    aspect: "@x//:y.bzl%z"
    exit: {"0": findings, default: error}
    transform: {kind: passthrough}
"#;
    let err = parse_declarative_check_manifest(manifest).unwrap_err();
    assert!(err.to_string().contains("must not set `aspect`"), "got: {err:#}");
}

#[test]
fn tool_invocations_still_require_needs() {
    let manifest = r#"
id: bad
mode: declarative
runtime: declarative-v1
api_version: v1
applies_to: ["**/*.rs"]
invocations:
  - id: bad
    run: t
    mode: batch
    args: ["{{files}}"]
    exit: {"0": findings, default: error}
    transform: {kind: passthrough}
"#;
    let err = parse_declarative_check_manifest(manifest).unwrap_err();
    assert!(
        err.to_string().contains("unknown binary `t`") || err.to_string().contains("must declare at least one binary"),
        "got: {err:#}"
    );
}
