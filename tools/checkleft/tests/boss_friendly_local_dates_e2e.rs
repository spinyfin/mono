//! End-to-end regression tests for `boss/friendly-local-dates-app` and
//! `boss/friendly-local-dates-engine` defined in `tools/boss/CHECKS.yaml`.
//!
//! Exercises the shipped policy entries through the real `Runner`,
//! `ConfigResolver` (anchored at `tools/boss/CHECKS.yaml` so `include` and
//! `exclude` globs are evaluated at their production directory depth), and the
//! bundled `text/forbidden-pattern` WebAssembly component.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use checkleft::check::CheckRegistry;
use checkleft::config::ConfigResolver;
use checkleft::external::{BundledExternalCheckPackageProvider, DefaultExternalCheckExecutor};
use checkleft::input::{ChangeKind, ChangeSet, ChangedFile};
use checkleft::output::{Finding, Severity};
use checkleft::runner::Runner;
use checkleft::source_tree::LocalSourceTree;
use tempfile::tempdir;

fn staged_path(env_var: &str, cargo_fallback_rel: &str) -> PathBuf {
    match std::env::var(env_var) {
        Ok(rlocationpath) => {
            let rf = runfiles::Runfiles::create().expect("runfiles must initialize under `bazel test`");
            let path = rf
                .rlocation(&rlocationpath)
                .unwrap_or_else(|| panic!("{env_var} rlocation `{rlocationpath}` must resolve"));
            assert!(
                path.exists(),
                "staged path for {env_var} must exist at {}",
                path.display()
            );
            path
        }
        Err(_) => {
            assert!(
                std::env::var_os("TEST_SRCDIR").is_none(),
                "running under `bazel test` without {env_var}; check BUILD.bazel data/env wiring"
            );
            let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
                .unwrap_or_else(|_| panic!("{env_var} or runtime CARGO_MANIFEST_DIR must be set"));
            PathBuf::from(manifest_dir).join(cargo_fallback_rel)
        }
    }
}

fn friendly_local_dates_checks_yaml() -> String {
    let checks_path = staged_path("CHECKLEFT_BOSS_CHECKS_YAML", "../boss/CHECKS.yaml");
    let raw = fs::read_to_string(&checks_path).expect("read tools/boss/CHECKS.yaml");
    let parsed: serde_yaml::Value = serde_yaml::from_str(&raw).expect("parse tools/boss/CHECKS.yaml");
    let selected: Vec<serde_yaml::Value> = parsed["checks"]
        .as_sequence()
        .expect("checks sequence")
        .iter()
        .filter(|entry| {
            matches!(
                entry["id"].as_str(),
                Some("boss/friendly-local-dates-app" | "boss/friendly-local-dates-engine")
            )
        })
        .cloned()
        .collect();
    assert_eq!(
        selected.len(),
        2,
        "expected both boss/friendly-local-dates-app and boss/friendly-local-dates-engine in tools/boss/CHECKS.yaml"
    );
    let mut doc = serde_yaml::Mapping::new();
    doc.insert(
        serde_yaml::Value::String("checks".to_owned()),
        serde_yaml::Value::Sequence(selected),
    );
    serde_yaml::to_string(&serde_yaml::Value::Mapping(doc)).expect("serialize filtered CHECKS.yaml")
}

fn build_executor(root: &Path) -> Arc<DefaultExternalCheckExecutor> {
    if let Ok(rlocationpath) = std::env::var("CHECKLEFT_PRECOMPILED_CWASM_DIR") {
        let rf = runfiles::Runfiles::create().expect("runfiles must initialize under `bazel test`");
        let cache_dir = rf
            .rlocation(&rlocationpath)
            .expect("precompiled cwasm rlocation must resolve");
        return Arc::new(
            DefaultExternalCheckExecutor::new_with_cache(root, cache_dir)
                .expect("executor with precompiled cwasm cache"),
        );
    }
    assert!(
        std::env::var_os("TEST_SRCDIR").is_none(),
        "running under `bazel test` without CHECKLEFT_PRECOMPILED_CWASM_DIR"
    );
    Arc::new(DefaultExternalCheckExecutor::new(root).expect("executor"))
}

async fn run_friendly_local_dates_policy(files: &[(&str, &str)]) -> Vec<(String, Finding)> {
    let temp = tempdir().expect("tempdir");
    let boss_dir = temp.path().join("tools/boss");
    fs::create_dir_all(&boss_dir).expect("create tools/boss");
    fs::write(boss_dir.join("CHECKS.yaml"), friendly_local_dates_checks_yaml()).expect("write CHECKS.yaml");

    let mut changed_files = Vec::with_capacity(files.len());
    for (rel_path, contents) in files {
        let full_path = temp.path().join(rel_path);
        fs::create_dir_all(full_path.parent().expect("parent dir")).expect("create parent dir");
        fs::write(&full_path, contents).expect("write fixture file");
        changed_files.push(ChangedFile {
            path: PathBuf::from(rel_path),
            kind: ChangeKind::Modified,
            old_path: None,
        });
    }

    let runner = Runner::with_external(
        Arc::new(CheckRegistry::new()),
        Arc::new(ConfigResolver::new(temp.path()).expect("config resolver")),
        Arc::new(LocalSourceTree::new(temp.path()).expect("source tree")),
        Arc::new(BundledExternalCheckPackageProvider),
        build_executor(temp.path()),
    );

    let mut changeset = ChangeSet::new(changed_files);
    // Match `checkleft run --all` (`mono-integrity`) where no diff hunks exist
    // and `changed_lines_only` evaluates the full file contents.
    changeset.whole_repo = true;

    runner
        .run_changeset(&changeset)
        .await
        .expect("run checks")
        .into_iter()
        .flat_map(|result| {
            let check_id = result.check_id;
            result
                .findings
                .into_iter()
                .map(move |finding| (check_id.clone(), finding))
        })
        .collect()
}

fn assert_single_pattern_error(
    findings: &[(String, Finding)],
    expected_check: &str,
    expected_pattern: &str,
    label: &str,
) {
    assert_eq!(
        findings.len(),
        1,
        "{label}: expected exactly one finding (`{expected_pattern}`), got {findings:?}"
    );
    let (check_id, finding) = &findings[0];
    assert_eq!(check_id, expected_check, "{label}: unexpected check_id");
    assert_eq!(finding.severity, Severity::Error, "{label}: expected error severity");
    let expected_remediation = format!("matched forbidden pattern `{expected_pattern}`");
    assert!(
        finding.remediations.iter().any(|r| r.contains(&expected_remediation)),
        "{label}: expected remediation containing `{expected_remediation}`, got {:?}",
        finding.remediations
    );
}

#[tokio::test]
async fn friendly_local_dates_accepts_false_positive_regressions_and_sanctioned_forms() {
    let findings = run_friendly_local_dates_policy(&[
        // Swift doc comment mentioning SwiftUI's selector notation `Text(_:style:.relative)`
        // above a view that formats user-visible timestamps with `FriendlyDate`.
        (
            "tools/boss/app-macos/Sources/Comments/CommentSidebar.swift",
            r#"import SwiftUI

/// Coarse ("2 minutes ago") rather than SwiftUI's built-in `Text(_:style:.relative)`,
/// or selector references such as `init(_:format:.dateTime)`.
struct CommentAgeChip: View {
    let createdAt: Date
    var body: some View {
        Text(FriendlyDate.relative(createdAt, now: Date()))
            .help(FriendlyDate.absolute(createdAt))
    }
}
"#,
        ),
        // Typed `Identifiable.ID` struct using `startEpochS` as machine identity
        // rather than interpolating `startEpochS` into a `String`.
        (
            "tools/boss/app-macos/Sources/TokenUsageQuotaModels.swift",
            r#"import Foundation

struct UsageQuotaBucket: Hashable, Identifiable {
    struct Series: Hashable {
        var driver: String
    }
    struct ID: Hashable {
        var series: Series
        var startEpochS: Int64
    }
    var driver: String
    var startEpochS: Int64
    var series: Series { Series(driver: driver) }
    var id: ID { ID(series: series, startEpochS: startEpochS) }
}
"#,
        ),
        // Excluded canonical formatters may call Foundation / chrono directly.
        (
            "tools/boss/app-macos/Sources/FriendlyDate.swift",
            r#"import Foundation
let f = DateFormatter()
let s = ISO8601DateFormatter().string(from: Date())
"#,
        ),
        (
            "tools/boss/engine/utils/src/iso8601.rs",
            r#"pub fn fmt_utc(dt: chrono::DateTime<chrono::Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}
"#,
        ),
        // Closing `"` of a string literal followed across lines (or on the same line)
        // by Rust control flow using a generation counter named `epoch` (`!= epoch {`, `match epoch {}`),
        // plus sanctioned audit markers (spaced and unspaced `{MARKER}` / `[engine-x]` stamps)
        // and identifier suffixes.
        (
            "tools/boss/engine/app/src/app/readoption.rs",
            r#"pub fn check_generation(cur: u64, epoch: u64, marker: &str, now: i64, started_epoch: i64) {
    tracing::info!("retrying worker pane reconciliation");
    if cur != epoch {
        return;
    }
    tracing::debug!("before empty match");
    match epoch {}
    tracing::debug!("after empty match");
    let _same_line = "done"; if cur == epoch { return; }
    let _audit_var = format!("{marker} epoch {now}: pure_rebase");
    let _audit_multiline = format!(
        "\n{marker} epoch {now}: reason=pure_rebase \
         detail=ok"
    );
    let _audit_lit = format!("[engine-reconcile] epoch {now}: parked");
    let _unspaced_brace = format!("{marker}epoch {now}: parked");
    let _unspaced_bracket = format!("[engine-x]epoch {now}: parked");
    let _ident_suffix = format!("started_epoch {started_epoch}");
    let _rfc3339 = boss_engine_utils::iso8601::format_epoch_iso8601(now);
}
"#,
        ),
    ])
    .await;

    assert!(
        findings.is_empty(),
        "expected zero findings for valid and regression fixtures, got {findings:?}"
    );
}

#[tokio::test]
async fn friendly_local_dates_app_rejects_real_violations() {
    let cases = [
        (
            "DateFormatter initializer",
            "let formatter = DateFormatter()\n",
            "ad-hoc-date-formatter",
        ),
        (
            "RelativeDateTimeFormatter usage",
            "let formatter = RelativeDateTimeFormatter()\n",
            "ad-hoc-date-formatter",
        ),
        (
            "SwiftUI Text relative style call",
            "let view = Text(created, style: .relative)\n",
            "swift-date-format-style",
        ),
        (
            "multiline SwiftUI Text date style call",
            "let view = Text(\n    created,\n    style: .date\n)\n",
            "swift-date-format-style",
        ),
        (
            "string interpolation with Text.DateStyle",
            r#"let view = Text("Updated \(created, style: .offset)")"#,
            "swift-date-format-style",
        ),
        (
            "first-argument Text.DateStyle helper call",
            "let view = makeBadge(style: .timer)\n",
            "swift-date-format-style",
        ),
        (
            "Foundation formatted(.dateTime)",
            "let label = created.formatted(.dateTime)\n",
            "swift-date-format-style",
        ),
        (
            "Foundation formatted(date:time:)",
            "let label = created.formatted(date: .abbreviated, time: .shortened)\n",
            "swift-date-format-style",
        ),
        (
            "Text(date, format: .dateTime)",
            "let view = Text(created, format: .dateTime)\n",
            "swift-date-format-style",
        ),
        (
            "ISO8601DateFormatter().string",
            "let raw = ISO8601DateFormatter().string(from: created)\n",
            "raw-timestamp-string",
        ),
        (
            "interpolated startEpochS",
            r#"let id = "\(series)-\(startEpochS)""#,
            "raw-timestamp-string",
        ),
        (
            "interpolated createdAt",
            r#"let row = "Created \(createdAt)""#,
            "raw-timestamp-string",
        ),
    ];

    for (label, source, expected_pattern) in cases {
        let findings =
            run_friendly_local_dates_policy(&[("tools/boss/app-macos/Sources/ViolationFixture.swift", source)]).await;
        assert_single_pattern_error(&findings, "boss/friendly-local-dates-app", expected_pattern, label);
    }
}

#[tokio::test]
async fn friendly_local_dates_engine_rejects_real_violations() {
    let cases = [
        (
            "preformatted UTC clock",
            r#"fn bad(dt: chrono::DateTime<chrono::Utc>) -> String { dt.format("%Y-%m-%d %H:%M UTC").to_string() }"#,
            "preformatted-utc-clock",
        ),
        (
            "hand-written Zulu suffix",
            r#"fn bad(dt: chrono::DateTime<chrono::Utc>) -> String { dt.format("%Y-%m-%dT%H:%M:%SZ").to_string() }"#,
            "hand-written-zone-suffix",
        ),
        (
            "hand-written %Z suffix",
            r#"fn bad(dt: chrono::DateTime<chrono::Utc>) -> String { dt.format("%Y-%m-%d %H:%M:%S %Z").to_string() }"#,
            "hand-written-zone-suffix",
        ),
        (
            "epoch at start of string",
            r#"fn bad(now: i64) -> String { format!("epoch {now}") }"#,
            "raw-epoch-in-prose",
        ),
        (
            "epoch after leading space",
            r#"fn bad(now: i64) -> String { format!(" epoch {now}") }"#,
            "raw-epoch-in-prose",
        ),
        (
            "epoch after newline escape",
            r#"fn bad(now: i64) -> String { format!("\nepoch {now}") }"#,
            "raw-epoch-in-prose",
        ),
        (
            "epoch in prose sentence",
            r#"fn bad(secs: i64, now: i64) -> String { format!("changed_at {secs} should be near current epoch {now}") }"#,
            "raw-epoch-in-prose",
        ),
        (
            "epoch after marker colon prose",
            r#"fn bad(marker: &str, now: i64) -> String { format!("{marker}: stalled at epoch {now}") }"#,
            "raw-epoch-in-prose",
        ),
        (
            "epoch after backslash line continuation",
            "fn bad(now: i64) -> String {\n    format!(\n        \"worker stalled \\\n         epoch {now}\"\n    )\n}\n",
            "raw-epoch-in-prose",
        ),
        (
            "epoch with positional placeholder",
            r#"fn bad(now: i64) -> String { format!("stalled at epoch {}", now) }"#,
            "raw-epoch-in-prose",
        ),
        (
            "epoch after physical newline inside a string literal",
            "fn bad(now: i64) -> String {\n    format!(\n        \"worker stalled at\nepoch {now} please retry\"\n    )\n}\n",
            "raw-epoch-in-prose",
        ),
        (
            "epoch before physical newline inside a string literal",
            "fn bad(now: i64) -> String {\n    format!(\n        \"worker stalled at epoch {now}\nplease retry\"\n    )\n}\n",
            "raw-epoch-in-prose",
        ),
    ];

    for (label, source, expected_pattern) in cases {
        let findings =
            run_friendly_local_dates_policy(&[("tools/boss/engine/app/src/violation_fixture.rs", source)]).await;
        assert_single_pattern_error(&findings, "boss/friendly-local-dates-engine", expected_pattern, label);
    }
}
