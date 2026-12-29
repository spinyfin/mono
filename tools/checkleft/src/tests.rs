use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use checkleft::output::{CheckResult, FileEdit, Finding, Location, Severity, SuggestedFix, Surface};

use checkleft::change_detection::environment::{CiEnvironment, resolve_head_sha};
use checkleft::change_detection::merge_queue::{pr_number_from_branch, pr_numbers_from_branch};
use checkleft::vcs::{GithubApiContext, GithubRetryPolicy, Vcs};

use checkleft::external::FixInvocationOutcome;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{
    ColorLevel, ExternalProviderMode, FixCheckPlan, FixPlan, OutputStyle, PrDescriptionResolution, TRUNCATE_HEAD_LINES,
    TRUNCATE_MAX_LINE_LEN, TRUNCATE_TAIL_LINES, branch_from_ci_env, ci_from_env, compute_fix_plan,
    distinct_applied_files, github_auth_unavailable_warning, invocation_root_from, json_run_output,
    normalize_optional_description, parse_external_provider_mode, parse_github_ref_pr_number,
    pr_numbers_for_description, render_fix_results, render_human_footer, render_human_results, render_no_checks_ran,
    resolve_github_token_from_sources, resolve_pr_description_with_github, resolve_ref_for_upload,
    should_show_progress, show_progress_from_raw, sort_results_for_output, still_failing_from_verify,
    truncate_tool_output,
};

#[test]
fn human_output_includes_line_and_column() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "typo".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "Found typo `teh`; use `the` instead.".to_owned(),
                location: Some(Location {
                    path: PathBuf::from("docs/CHECKS.toml"),
                    line: Some(12),
                    column: Some(5),
                }),
                surface: None,
                remediations: vec!["Replace typo.".to_owned()],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(12),
    );

    assert!(output.contains("error[typo]: Found typo `teh`; use `the` instead."));
    assert!(output.contains("  --> docs/CHECKS.toml:12:5"));
    assert!(output.contains("   = to resolve: Replace typo."));
}

#[test]
fn human_output_omits_ansi_when_color_is_disabled() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "file-size".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Warning,
                message: "File exceeds configured line count.".to_owned(),
                location: Some(Location {
                    path: PathBuf::from("backend/src/lib.rs"),
                    line: Some(200),
                    column: None,
                }),
                surface: None,
                remediations: vec![],
                suggested_fix: Some(SuggestedFix {
                    description: "Split file by module.".to_owned(),
                    edits: vec![FileEdit {
                        path: PathBuf::from("backend/src/lib.rs"),
                        old_text: "old".to_owned(),
                        new_text: "new".to_owned(),
                    }],
                }),
            }],
        }],
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(12),
    );

    assert!(!output.contains("\u{1b}["));
    assert!(output.contains("  --> backend/src/lib.rs:200"));
    assert!(output.contains("   = fix: Split file by module. (1 edit)"));
}

#[test]
fn human_output_renders_surface_for_changeset_scoped_finding() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "text/forbidden-pattern".to_owned(),
            findings: vec![
                Finding {
                    fixable: false,
                    severity: Severity::Error,
                    message: "Do not reference the brief in the PR description.".to_owned(),
                    location: None,
                    surface: Some(Surface::PrDescription),
                    remediations: vec!["matched forbidden pattern `boss-brief-reference`".to_owned()],
                    suggested_fix: None,
                },
                Finding {
                    fixable: false,
                    severity: Severity::Error,
                    message: "Do not reference the brief in the commit message.".to_owned(),
                    location: None,
                    surface: Some(Surface::CommitMessage),
                    remediations: vec![],
                    suggested_fix: None,
                },
            ],
        }],
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("  --> <pr description>\n"));
    assert!(output.contains("  --> <commit message>\n"));
}

#[test]
fn human_output_renders_unknown_for_locationless_finding_without_surface() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "some-check".to_owned(),
            findings: vec![make_finding_no_location(Severity::Error)],
        }],
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("  --> <unknown>\n"));
}

#[test]
fn human_output_message_is_bold_when_color_enabled() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "typo".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "Found typo.".to_owned(),
                location: None,
                surface: None,
                remediations: vec!["Fix it.".to_owned()],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::Basic,
        },
        Duration::from_secs(1),
    );

    // Message text is wrapped in bold ANSI
    assert!(output.contains("\u{1b}[1mFound typo.\u{1b}[0m"));
    // Help body is wrapped in dim ANSI
    assert!(output.contains("\u{1b}[2mFix it.\u{1b}[0m"));
}

#[test]
fn human_output_help_body_uses_256_gray_when_color256_enabled() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "typo".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "Found typo.".to_owned(),
                location: None,
                surface: None,
                remediations: vec!["Fix it.".to_owned()],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::Color256,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("\u{1b}[38;5;244mFix it.\u{1b}[0m"));
}

#[test]
fn human_output_help_body_uses_truecolor_gray_when_truecolor_enabled() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "typo".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "Found typo.".to_owned(),
                location: None,
                surface: None,
                remediations: vec!["Fix it.".to_owned()],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::TrueColor,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("\u{1b}[38;2;150;150;150mFix it.\u{1b}[0m"));
}

#[test]
fn human_output_multi_line_remediation_renders_as_bullets() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "check-id".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "something is wrong".to_owned(),
                location: None,
                surface: None,
                remediations: vec![
                    "Do option A.".to_owned(),
                    "Do option B.".to_owned(),
                    "Do option C.".to_owned(),
                ],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("   = to resolve:"));
    assert!(output.contains("   - Do option A."));
    assert!(output.contains("   - Do option B."));
    assert!(output.contains("   - Do option C."));
    assert!(!output.contains("   = help:"));
}

#[test]
fn human_output_multi_line_remediation_uses_circle_bullet_when_color_enabled() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "check-id".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "something is wrong".to_owned(),
                location: None,
                surface: None,
                remediations: vec!["Do option A.".to_owned(), "Do option B.".to_owned()],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::Basic,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("   ○ "));
    assert!(!output.contains("   - "));
}

#[test]
fn finding_with_multiple_remediations_renders_as_bullet_list() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "check-id".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "something is wrong".to_owned(),
                location: None,
                surface: None,
                remediations: vec!["Do option A.".to_owned(), "Do option B.".to_owned()],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("   = to resolve:"));
    assert!(output.contains("   - Do option A."));
    assert!(output.contains("   - Do option B."));
}

#[test]
fn finding_with_multiple_remediations_uses_circle_bullet_when_color_enabled() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "check-id".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "something is wrong".to_owned(),
                location: None,
                surface: None,
                remediations: vec!["Do option A.".to_owned(), "Do option B.".to_owned()],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::Basic,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("   ○ "));
    assert!(!output.contains("   - "));
}

#[test]
fn finding_with_single_remediation_renders_inline() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "check-id".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "something is wrong".to_owned(),
                location: None,
                surface: None,
                remediations: vec!["Fix the issue.".to_owned()],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("   = to resolve: Fix the issue."));
    assert!(!output.contains("   - "));
    assert!(!output.contains("   ○ "));
}

#[test]
fn human_output_check_id_is_gray_when_color_enabled() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "no-debug-logging".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "Found debug log.".to_owned(),
                location: None,
                surface: None,
                remediations: vec![],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::Basic,
        },
        Duration::from_secs(1),
    );

    // Severity keyword is bold-red, check id is dimmed
    assert!(output.contains("\u{1b}[1;31merror\u{1b}[0m[\u{1b}[2mno-debug-logging\u{1b}[0m]"));
}

#[test]
fn human_output_check_id_is_plain_when_color_disabled() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "no-debug-logging".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "Found debug log.".to_owned(),
                location: None,
                surface: None,
                remediations: vec![],
                suggested_fix: None,
            }],
        }],
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(1),
    );

    assert!(output.contains("error[no-debug-logging]:"));
    assert!(!output.contains("\u{1b}["));
}

#[test]
fn human_output_no_findings_includes_elapsed_time() {
    let output = render_human_results(
        &[CheckResult {
            check_id: "example".to_owned(),
            findings: vec![],
        }],
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(12),
    );

    assert_eq!(output, "checks: no findings (1 checks ran in 12s)\n");
}

#[test]
fn output_sorting_prioritizes_error_checks_before_warning_checks() {
    let mut results = vec![
        CheckResult {
            check_id: "alpha-warning".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Warning,
                message: "warning finding".to_owned(),
                location: None,
                surface: None,
                remediations: vec![],
                suggested_fix: None,
            }],
        },
        CheckResult {
            check_id: "zeta-error".to_owned(),
            findings: vec![Finding {
                fixable: false,
                severity: Severity::Error,
                message: "error finding".to_owned(),
                location: None,
                surface: None,
                remediations: vec![],
                suggested_fix: None,
            }],
        },
    ];

    sort_results_for_output(&mut results);

    assert_eq!(results[0].check_id, "zeta-error");
    assert_eq!(results[1].check_id, "alpha-warning");
}

#[test]
fn output_sorting_orders_findings_within_each_check_by_severity() {
    let mut results = vec![CheckResult {
        check_id: "mixed".to_owned(),
        findings: vec![
            Finding {
                fixable: false,
                severity: Severity::Warning,
                message: "warning finding".to_owned(),
                location: None,
                surface: None,
                remediations: vec![],
                suggested_fix: None,
            },
            Finding {
                fixable: false,
                severity: Severity::Info,
                message: "info finding".to_owned(),
                location: None,
                surface: None,
                remediations: vec![],
                suggested_fix: None,
            },
            Finding {
                fixable: false,
                severity: Severity::Error,
                message: "error finding".to_owned(),
                location: None,
                surface: None,
                remediations: vec![],
                suggested_fix: None,
            },
        ],
    }];

    sort_results_for_output(&mut results);

    let severities: Vec<_> = results[0].findings.iter().map(|finding| finding.severity).collect();
    assert_eq!(severities, vec![Severity::Error, Severity::Warning, Severity::Info]);
}

#[test]
fn normalize_optional_description_trims_and_filters_empty_values() {
    assert_eq!(normalize_optional_description(None), None);
    assert_eq!(normalize_optional_description(Some("".to_owned())), None);
    assert_eq!(
        normalize_optional_description(Some("  235  ".to_owned())),
        Some("235".to_owned())
    );
}

#[test]
fn parse_external_provider_mode_defaults_to_auto() {
    let parsed = parse_external_provider_mode(None).expect("parse mode");
    assert_eq!(parsed, ExternalProviderMode::Auto);
}

#[test]
fn parse_external_provider_mode_accepts_supported_values() {
    assert_eq!(
        parse_external_provider_mode(Some("file-only".to_owned())).expect("parse"),
        ExternalProviderMode::FileOnly
    );
    assert_eq!(
        parse_external_provider_mode(Some("generated-only".to_owned())).expect("parse"),
        ExternalProviderMode::GeneratedOnly
    );
    assert_eq!(
        parse_external_provider_mode(Some("off".to_owned())).expect("parse"),
        ExternalProviderMode::Off
    );
}

#[test]
fn parse_external_provider_mode_rejects_invalid_values() {
    let error = parse_external_provider_mode(Some("unknown".to_owned())).expect_err("must fail");
    assert!(error.to_string().contains("invalid `CHECKLEFT_EXTERNAL_PROVIDER_MODE`"));
}

// --- parse_github_ref_pr_number ---

#[test]
fn github_ref_pr_number_extracts_from_merge_ref() {
    assert_eq!(parse_github_ref_pr_number("refs/pull/42/merge"), Some("42".to_owned()));
}

#[test]
fn github_ref_pr_number_extracts_from_head_ref() {
    assert_eq!(parse_github_ref_pr_number("refs/pull/123/head"), Some("123".to_owned()));
}

#[test]
fn github_ref_pr_number_returns_none_for_branch_ref() {
    assert_eq!(parse_github_ref_pr_number("refs/heads/main"), None);
}

#[test]
fn github_ref_pr_number_returns_none_for_non_integer() {
    assert_eq!(parse_github_ref_pr_number("refs/pull/notanumber/merge"), None);
}

// --- detect_current_branch (env-based paths only; VCS fallback requires real repo) ---

#[test]
fn detect_current_branch_uses_buildkite_branch() {
    let env = CiEnvironment {
        buildkite: true,
        buildkite_branch: Some("boss/exec_abc123".to_owned()),
        buildkite_pull_request: Some("false".to_owned()),
        ..Default::default()
    };
    let env_with_gha_too = CiEnvironment {
        github_head_ref: Some("gha-branch".to_owned()),
        ..env
    };
    assert_eq!(
        branch_from_ci_env(&env_with_gha_too).as_deref(),
        Some("boss/exec_abc123")
    );
}

#[test]
fn detect_current_branch_skips_merge_queue_branch() {
    let env = CiEnvironment {
        buildkite: true,
        buildkite_branch: Some("gh-readonly-queue/main/pr-42-3f022644be91".to_owned()),
        github_head_ref: Some("feature-branch".to_owned()),
        ..Default::default()
    };
    assert_eq!(branch_from_ci_env(&env).as_deref(), Some("feature-branch"));
}

#[test]
fn detect_current_branch_skips_trunk_queue_branch() {
    let bk_env = CiEnvironment {
        buildkite: true,
        buildkite_branch: Some("trunk-merge/pr-42/550e8400-e29b-41d4-a716-446655440000".to_owned()),
        github_head_ref: Some("feature-branch".to_owned()),
        ..Default::default()
    };
    assert_eq!(branch_from_ci_env(&bk_env).as_deref(), Some("feature-branch"));

    let gha_env = CiEnvironment {
        github_actions: true,
        github_ref: Some("refs/heads/trunk-merge/pr-42/550e8400-e29b-41d4-a716-446655440000".to_owned()),
        ..Default::default()
    };
    assert_eq!(branch_from_ci_env(&gha_env), None);

    // Ordinary developer branches that happen to start with `trunk-` must not be filtered.
    let dev_branch_env = CiEnvironment {
        buildkite: true,
        buildkite_branch: Some("trunk-migration/docs".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        branch_from_ci_env(&dev_branch_env).as_deref(),
        Some("trunk-migration/docs")
    );
}

// --- merge-queue PR description selection ---

#[test]
fn merge_queue_branch_extracts_pr_number() {
    assert_eq!(
        pr_number_from_branch("gh-readonly-queue/main/pr-2621-3f022644be91"),
        Some("2621".to_owned())
    );
}

#[test]
fn merge_queue_branch_handles_multi_segment_target() {
    // Target segments can themselves contain slashes in principle; the PR
    // number always sits in the final segment.
    assert_eq!(
        pr_number_from_branch("gh-readonly-queue/release/2026-01/pr-7-abc123"),
        Some("7".to_owned())
    );
}

#[test]
fn merge_queue_branch_returns_no_pr_for_non_merge_queue_branch() {
    assert_eq!(pr_number_from_branch("boss/exec_abc123"), None);
}

#[test]
fn merge_queue_branch_returns_no_pr_when_pr_segment_missing() {
    assert_eq!(pr_number_from_branch("gh-readonly-queue/main/notapr-42"), None);
}

#[test]
fn merge_queue_branch_returns_no_pr_for_non_numeric_pr_segment() {
    assert_eq!(pr_number_from_branch("gh-readonly-queue/main/pr-abc-sha"), None);
}

#[test]
fn pr_numbers_for_description_uses_all_merge_group_prs() {
    let env = CiEnvironment {
        buildkite_branch: Some("gh-readonly-queue/main/pr-123-pr-124-abc".to_owned()),
        ..Default::default()
    };
    assert_eq!(pr_numbers_for_description(&env), ["123", "124"]);
    assert!(pr_numbers_for_description(&CiEnvironment::default()).is_empty());
    assert_eq!(
        pr_numbers_from_branch("gh-readonly-queue/main/pr-123-pr-124-abc"),
        ["123", "124"]
    );
}

#[test]
fn pr_numbers_for_description_recovers_trunk_queue_pr_number() {
    for (branch, expected) in [
        ("trunk-merge/pr-42/550e8400-e29b-41d4-a716-446655440000", "42"),
        ("trunk-temp/pr-978/550e8400-e29b-41d4-a716-446655440000", "978"),
        (
            "trunk-conflict-investigation/pr-7/550e8400-e29b-41d4-a716-446655440000/abc123",
            "7",
        ),
    ] {
        let env = CiEnvironment {
            buildkite: true,
            buildkite_pull_request: Some("false".to_owned()),
            buildkite_branch: Some(branch.to_owned()),
            ..Default::default()
        };
        assert_eq!(pr_numbers_for_description(&env), [expected], "{branch}");
    }

    let gha_env = CiEnvironment {
        github_actions: true,
        github_event_name: Some("push".to_owned()),
        github_ref: Some("refs/heads/trunk-merge/pr-99/550e8400-e29b-41d4-a716-446655440000".to_owned()),
        ..Default::default()
    };
    assert_eq!(pr_numbers_for_description(&gha_env), ["99"]);
}

#[test]
fn pr_numbers_for_description_recovers_gha_merge_group_gh_readonly_queue_refs() {
    let env = CiEnvironment {
        github_actions: true,
        github_event_name: Some("merge_group".to_owned()),
        github_ref: Some("refs/heads/gh-readonly-queue/main/pr-123-pr-124-abc".to_owned()),
        ..Default::default()
    };
    assert_eq!(pr_numbers_for_description(&env), ["123", "124"]);
    assert_eq!(branch_from_ci_env(&env), None);
}

// --- resolve_ref_for_upload merge-queue branch ---

#[test]
fn resolve_ref_for_upload_uses_synthetic_merge_queue_branch() {
    use checkleft::vcs::Vcs;

    let env = CiEnvironment {
        buildkite: true,
        buildkite_branch: Some("gh-readonly-queue/main/pr-2621-3f022644be91".to_owned()),
        buildkite_pull_request: Some("false".to_owned()),
        buildkite_commit: Some("synthetic-merge-sha".to_owned()),
        ..Default::default()
    };
    // The branch alone resolves a ref before any VCS fallback is consulted.
    // Still need a real (empty) repo on disk since `Vcs` has no other public
    // constructor.
    let temp = tempfile::tempdir().expect("temp dir");
    test_git::init_repo_with_branch(temp.path(), "main");
    let vcs = Vcs::detect(temp.path()).expect("detect vcs");

    assert_eq!(
        resolve_ref_for_upload(&env, &vcs),
        Some("refs/heads/gh-readonly-queue/main/pr-2621-3f022644be91".to_owned())
    );
    assert_eq!(resolve_head_sha(&env, None).as_deref(), Some("synthetic-merge-sha"));
}

#[test]
fn resolve_ref_for_upload_uses_synthetic_trunk_queue_branch() {
    use checkleft::vcs::Vcs;

    let env = CiEnvironment {
        buildkite: true,
        buildkite_branch: Some("trunk-merge/pr-2621/550e8400-e29b-41d4-a716-446655440000".to_owned()),
        buildkite_pull_request: Some("false".to_owned()),
        buildkite_commit: Some("synthetic-trunk-sha".to_owned()),
        ..Default::default()
    };
    let temp = tempfile::tempdir().expect("temp dir");
    test_git::init_repo_with_branch(temp.path(), "main");
    let vcs = Vcs::detect(temp.path()).expect("detect vcs");

    assert_eq!(
        resolve_ref_for_upload(&env, &vcs),
        Some("refs/heads/trunk-merge/pr-2621/550e8400-e29b-41d4-a716-446655440000".to_owned())
    );
    assert_eq!(resolve_head_sha(&env, None).as_deref(), Some("synthetic-trunk-sha"));
}

#[test]
fn detect_current_branch_gha_push_parses_refs_heads() {
    let github_ref = "refs/heads/boss/exec_abc";
    let branch = github_ref.strip_prefix("refs/heads/").map(|b| b.to_owned());
    assert_eq!(branch.as_deref(), Some("boss/exec_abc"));
}

#[test]
fn detect_current_branch_gha_push_ignores_pull_request_ref() {
    // On GHA push events, GITHUB_REF starts with refs/heads/, not refs/pull/.
    // Confirm we don't extract a branch from a PR ref on the push path.
    let github_ref = "refs/pull/42/merge";
    let branch = github_ref.strip_prefix("refs/heads/").map(|b| b.to_owned());
    assert_eq!(branch, None, "should not extract branch from pull-request ref");
}

// --- resolve_github_token_from_sources ---

#[test]
fn resolve_github_token_checkleft_gh_token_beats_all() {
    // CHECKLEFT_GH_TOKEN is the highest-priority source; it wins over all others.
    let token = resolve_github_token_from_sources(
        Some("checkleft-token"),
        Some("checks-token"),
        Some("gh-token-env"),
        Some("github-token-env"),
        Some("gh-cli-token"),
    );
    assert_eq!(token.as_deref(), Some("checkleft-token"));
}

#[test]
fn resolve_github_token_checks_github_token_beats_gh_token_and_below() {
    // CHECKS_GITHUB_TOKEN is second priority; it wins when CHECKLEFT_GH_TOKEN is absent.
    let token = resolve_github_token_from_sources(
        None,
        Some("checks-token"),
        Some("gh-token-env"),
        Some("github-token-env"),
        Some("gh-cli-token"),
    );
    assert_eq!(token.as_deref(), Some("checks-token"));
}

#[test]
fn resolve_github_token_gh_token_env_beats_github_token_and_gh_cli() {
    let token = resolve_github_token_from_sources(
        None,
        None,
        Some("gh-token-env"),
        Some("github-token-env"),
        Some("gh-cli-token"),
    );
    assert_eq!(token.as_deref(), Some("gh-token-env"));
}

#[test]
fn resolve_github_token_github_token_env_beats_gh_cli() {
    let token = resolve_github_token_from_sources(None, None, None, Some("github-token-env"), Some("gh-cli-token"));
    assert_eq!(token.as_deref(), Some("github-token-env"));
}

#[test]
fn resolve_github_token_falls_back_to_gh_cli_when_no_env_vars() {
    // Simulates a developer workstation where no token env vars are set but
    // `gh auth login` has been run — the gh cli token should be used.
    let token = resolve_github_token_from_sources(None, None, None, None, Some("gh-cli-token"));
    assert_eq!(token.as_deref(), Some("gh-cli-token"));
}

#[test]
fn resolve_github_token_returns_none_when_gh_missing_and_no_env_vars() {
    // Simulates the gh-missing / unauthenticated path: gh_cli_token is None
    // (as try_gh_auth_token() returns when gh is absent or unauthenticated)
    // and no env vars are set. This is the warning path.
    let token = resolve_github_token_from_sources(None, None, None, None, None);
    assert_eq!(token, None);
}

#[test]
fn resolve_github_token_ignores_empty_string_source() {
    // An empty env var (or empty gh output) must not win over a real token.
    let token = resolve_github_token_from_sources(Some(""), None, None, None, Some("gh-cli-token"));
    assert_eq!(token.as_deref(), Some("gh-cli-token"));
}

#[test]
fn resolve_github_token_ignores_whitespace_only_source() {
    let token = resolve_github_token_from_sources(Some("   "), None, None, None, Some("gh-cli-token"));
    assert_eq!(token.as_deref(), Some("gh-cli-token"));
}

#[test]
fn resolve_github_token_trims_whitespace_from_token() {
    // gh auth token output may include a trailing newline.
    let token = resolve_github_token_from_sources(None, None, None, None, Some("  gh-cli-token\n  "));
    assert_eq!(token.as_deref(), Some("gh-cli-token"));
}

// --- progress auto-detection (should_show_progress / detect_ci) ---

#[test]
fn progress_auto_on_for_interactive_color_terminal() {
    // tty stdout + tty stderr + color + not CI → on.
    assert!(should_show_progress(None, ColorLevel::Basic, true, true, false));
    assert!(should_show_progress(None, ColorLevel::TrueColor, true, true, false));
}

#[test]
fn progress_auto_off_without_color() {
    // NO_COLOR / non-color terminal collapses ColorLevel to None → off.
    assert!(!should_show_progress(None, ColorLevel::None, true, true, false));
}

#[test]
fn progress_auto_off_when_piped() {
    // stdout not a terminal (piped) → off, even with color forced.
    assert!(!should_show_progress(None, ColorLevel::Basic, false, true, false));
    // stderr not a terminal → off.
    assert!(!should_show_progress(None, ColorLevel::Basic, true, false, false));
}

#[test]
fn progress_auto_off_in_ci() {
    assert!(!should_show_progress(None, ColorLevel::Basic, true, true, true));
}

#[test]
fn progress_flag_forces_regardless_of_environment() {
    // --show-progress=false forces off even on a perfect interactive terminal.
    assert!(!should_show_progress(
        Some(false),
        ColorLevel::TrueColor,
        true,
        true,
        false
    ));
    // --show-progress=true forces on even when piped / no-color / CI.
    assert!(should_show_progress(Some(true), ColorLevel::None, false, false, true));
}

#[test]
fn show_progress_env_maps_onto_the_flag_values() {
    assert_eq!(show_progress_from_raw(Some("false")), Some(false));
    assert_eq!(show_progress_from_raw(Some("0")), Some(false));
    assert_eq!(show_progress_from_raw(Some("true")), Some(true));
    assert_eq!(show_progress_from_raw(Some("1")), Some(true));
    assert_eq!(show_progress_from_raw(Some("")), None);
    assert_eq!(show_progress_from_raw(None), None);
}

#[test]
fn ci_from_env_recognizes_truthy_and_falsey_values() {
    assert!(ci_from_env(Some("true")));
    assert!(ci_from_env(Some("1")));
    assert!(!ci_from_env(Some("false")), "literal `false` must not count as CI");
    assert!(!ci_from_env(Some("0")), "literal `0` must not count as CI");
    assert!(!ci_from_env(Some("")), "empty CI must not count as CI");
    assert!(!ci_from_env(None), "unset CI must not count as CI");
}

// --- byte-identical disabled output (snapshot) ---

fn snapshot_results() -> Vec<CheckResult> {
    vec![CheckResult {
        check_id: "typo".to_owned(),
        findings: vec![Finding {
            fixable: false,
            severity: Severity::Error,
            message: "Found typo.".to_owned(),
            location: Some(Location {
                path: PathBuf::from("a.rs"),
                line: Some(3),
                column: Some(5),
            }),
            surface: None,
            remediations: vec!["Fix it.".to_owned()],
            suggested_fix: None,
        }],
    }]
}

#[test]
fn disabled_path_output_is_byte_identical_snapshot() {
    // Pins the exact bytes of the non-interactive human output. The interactive
    // path must never change this; `--show-progress=false` routes here verbatim.
    let output = render_human_results(
        &snapshot_results(),
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(1),
    );
    assert_eq!(
        output,
        "error[typo]: Found typo.\n  --> a.rs:3:5\n   = to resolve: Fix it.\n\nsummary: 1 error(s), 0 warning(s), 0 info finding(s)\n"
    );
}

#[test]
fn footer_recaps_errors_then_summary_for_has_findings() {
    // On the interactive path the finding bodies stream live into the log area,
    // which on a long run can scroll far above where a reader (or `tail`) looks.
    // The footer re-renders error-severity findings as a recap ahead of the
    // summary line, so the failure is still visible at the end of the log.
    let footer = render_human_footer(
        &snapshot_results(),
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(1),
    );
    assert_eq!(
        footer,
        "error[typo]: Found typo.\n  --> a.rs:3:5\n   = to resolve: Fix it.\n\nsummary: 1 error(s), 0 warning(s), 0 info finding(s)\n"
    );
}

#[test]
fn footer_omits_recap_when_no_errors() {
    // Warning/info-only runs don't need the recap — those findings already
    // streamed live and there's no failure a reader would be hunting for at
    // the tail of the log.
    let warning_only = vec![CheckResult {
        check_id: "example".to_owned(),
        findings: vec![Finding {
            fixable: false,
            severity: Severity::Warning,
            message: "Heads up.".to_owned(),
            location: None,
            surface: None,
            remediations: vec![],
            suggested_fix: None,
        }],
    }];
    let style = OutputStyle {
        level: ColorLevel::None,
    };
    let footer = render_human_footer(&warning_only, style, Duration::from_secs(1));
    assert_eq!(footer, "summary: 0 error(s), 1 warning(s), 0 info finding(s)\n");
}

#[test]
fn footer_matches_disabled_output_for_no_findings_and_no_checks() {
    let style = OutputStyle {
        level: ColorLevel::None,
    };
    // No findings: footer is identical to the disabled path's whole output.
    let no_findings = vec![CheckResult {
        check_id: "example".to_owned(),
        findings: vec![],
    }];
    assert_eq!(
        render_human_footer(&no_findings, style, Duration::from_secs(12)),
        render_human_results(&no_findings, style, Duration::from_secs(12)),
    );
    // No checks at all.
    assert_eq!(
        render_human_footer(&[], style, Duration::from_secs(0)),
        render_human_results(&[], style, Duration::from_secs(0)),
    );
}

// --- invocation_root_from (bazel run cwd / scope consistency) ---

#[test]
fn invocation_root_prefers_build_working_directory_when_it_is_a_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bwd = tmp.path().to_path_buf();
    let cwd = PathBuf::from("/some/bazel/runfiles/_main");
    let root = invocation_root_from(Some(bwd.as_os_str().to_owned()), cwd);
    assert_eq!(root, bwd, "BUILD_WORKING_DIRECTORY must win over process cwd");
}

#[test]
fn invocation_root_falls_back_to_cwd_when_build_working_directory_absent() {
    let cwd = PathBuf::from("/real/workspace");
    let root = invocation_root_from(None, cwd.clone());
    assert_eq!(root, cwd);
}

#[test]
fn invocation_root_falls_back_to_cwd_when_build_working_directory_is_not_a_dir() {
    let cwd = PathBuf::from("/real/workspace");
    let root = invocation_root_from(Some(std::ffi::OsString::from("/no/such/path/at/all")), cwd.clone());
    assert_eq!(root, cwd, "stale BUILD_WORKING_DIRECTORY must not hard-fail the run");
}

// --- render_no_checks_ran (non-empty scope, zero checks) ---

#[test]
fn no_checks_ran_with_nonempty_scope_is_not_a_silent_pass() {
    let style = OutputStyle {
        level: ColorLevel::None,
    };
    let msg = render_no_checks_ran(style, 1872);
    assert!(msg.contains("1872"), "must report the resolved file count: {msg}");
    assert!(msg.contains("not a clean pass"), "must not read as a clean pass: {msg}");
    assert!(
        msg.contains("show-plan"),
        "must point the developer at show-plan: {msg}"
    );
    assert!(
        msg.contains("BUILD_WORKING_DIRECTORY"),
        "must name the bazel-run cwd fix: {msg}"
    );
    // Must not be the terse silent-pass line alone.
    assert_ne!(msg, "No checks ran.\n");
}

// --- github_auth_unavailable_warning ---

#[test]
fn github_auth_unavailable_warning_names_all_env_vars_and_gh_cli() {
    let msg = github_auth_unavailable_warning("example/repo");
    assert!(
        msg.contains("CHECKLEFT_GH_TOKEN"),
        "must mention CHECKLEFT_GH_TOKEN (canonical var)"
    );
    assert!(msg.contains("CHECKS_GITHUB_TOKEN"), "must mention CHECKS_GITHUB_TOKEN");
    assert!(msg.contains("GH_TOKEN"), "must mention GH_TOKEN");
    assert!(msg.contains("GITHUB_TOKEN"), "must mention GITHUB_TOKEN");
    assert!(msg.contains("gh auth token"), "must mention gh auth token");
    assert!(msg.contains("gh auth login"), "must tell user how to fix it");
    assert!(msg.contains("example/repo"), "must name the repository");
}

#[test]
fn github_auth_unavailable_warning_lists_checkleft_gh_token_first() {
    let msg = github_auth_unavailable_warning("example/repo");
    let checkleft_pos = msg.find("CHECKLEFT_GH_TOKEN").expect("CHECKLEFT_GH_TOKEN must appear");
    let checks_pos = msg
        .find("CHECKS_GITHUB_TOKEN")
        .expect("CHECKS_GITHUB_TOKEN must appear");
    assert!(
        checkleft_pos < checks_pos,
        "CHECKLEFT_GH_TOKEN must appear before CHECKS_GITHUB_TOKEN in the warning"
    );
}

// --- PrDescriptionResolution (PR description three-state contract) ---

#[test]
fn pr_description_resolution_status_lines_are_distinguishable() {
    let resolved = PrDescriptionResolution::Resolved("hello".to_owned());
    let not_applicable = PrDescriptionResolution::NotApplicable;
    let unavailable = PrDescriptionResolution::Unavailable {
        reason: "boom".to_owned(),
    };

    let resolved_line = resolved.status_line();
    let n_a_line = not_applicable.status_line();
    let unavail_line = unavailable.status_line();

    assert!(resolved_line.contains("scanned"), "{resolved_line}");
    assert!(resolved_line.contains("5 bytes"), "{resolved_line}");
    assert!(n_a_line.contains("not applicable"), "{n_a_line}");
    assert!(n_a_line.contains("no open PR"), "{n_a_line}");
    assert!(unavail_line.contains("UNAVAILABLE"), "{unavail_line}");
    assert!(unavail_line.contains("boom"), "{unavail_line}");

    // The three lines must not collapse to the same text — that was the core harm.
    assert_ne!(resolved_line, n_a_line);
    assert_ne!(resolved_line, unavail_line);
    assert_ne!(n_a_line, unavail_line);
}

#[test]
fn pr_description_resolution_into_changeset_fields_three_states() {
    assert_eq!(
        PrDescriptionResolution::Resolved("body".to_owned()).into_changeset_fields(),
        (Some("body".to_owned()), None)
    );
    assert_eq!(
        PrDescriptionResolution::NotApplicable.into_changeset_fields(),
        (None, None)
    );
    assert_eq!(
        PrDescriptionResolution::Unavailable {
            reason: "no token".to_owned()
        }
        .into_changeset_fields(),
        (None, Some("no token".to_owned()))
    );
}

fn vcs_for_pr_description_resolution_test() -> (tempfile::TempDir, Vcs) {
    let temp = tempfile::tempdir().expect("temp dir");
    test_git::init_repo_with_branch(temp.path(), "main");
    let vcs = Vcs::detect(temp.path()).expect("detect vcs");
    (temp, vcs)
}

fn github_api_context_for_test(base_url: &str, timeout: Duration) -> GithubApiContext<'_> {
    GithubApiContext::new(base_url, timeout).with_retry(GithubRetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_millis(5),
        max_delay: Duration::from_millis(20),
        budget: Duration::from_secs(2),
        jitter: false,
    })
}

#[tokio::test]
async fn resolve_pr_description_marks_known_pr_body_failure_unavailable() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/o/r/pulls/42"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let (_temp, vcs) = vcs_for_pr_description_resolution_test();

    let resolution = resolve_pr_description_with_github(
        "o/r",
        Some("42"),
        &CiEnvironment::default(),
        &vcs,
        github_api_context_for_test(&server.uri(), Duration::from_secs(1)),
        Some("token"),
    )
    .await
    .expect("non-timeout failure becomes unavailable");

    assert!(matches!(resolution, PrDescriptionResolution::Unavailable { ref reason } if reason.contains("HTTP 500")));
}

#[tokio::test]
async fn resolve_pr_description_without_github_token_is_not_applicable() {
    let (_temp, vcs) = vcs_for_pr_description_resolution_test();

    let resolution = resolve_pr_description_with_github(
        "o/r",
        Some("42"),
        &CiEnvironment::default(),
        &vcs,
        github_api_context_for_test("http://127.0.0.1:9", Duration::from_secs(1)),
        None,
    )
    .await
    .expect("missing credentials must not attempt a GitHub API call");

    assert_eq!(resolution, PrDescriptionResolution::NotApplicable);
}

#[tokio::test]
async fn resolve_pr_description_marks_empty_branch_lookup_not_applicable() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/o/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
        .mount(&server)
        .await;
    let (_temp, vcs) = vcs_for_pr_description_resolution_test();
    let env = CiEnvironment {
        buildkite_branch: Some("feature".to_owned()),
        ..Default::default()
    };

    let resolution = resolve_pr_description_with_github(
        "o/r",
        None,
        &env,
        &vcs,
        github_api_context_for_test(&server.uri(), Duration::from_secs(1)),
        Some("token"),
    )
    .await
    .expect("empty lookup is a valid no-PR response");

    assert_eq!(resolution, PrDescriptionResolution::NotApplicable);
}

#[tokio::test]
async fn resolve_pr_description_marks_failed_branch_lookup_unavailable() {
    for status in [401, 403] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/pulls"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let (_temp, vcs) = vcs_for_pr_description_resolution_test();
        let env = CiEnvironment {
            buildkite_branch: Some("feature".to_owned()),
            ..Default::default()
        };

        let resolution = resolve_pr_description_with_github(
            "o/r",
            None,
            &env,
            &vcs,
            github_api_context_for_test(&server.uri(), Duration::from_secs(1)),
            Some("token"),
        )
        .await
        .expect("non-timeout lookup failure becomes unavailable");

        assert!(
            matches!(resolution, PrDescriptionResolution::Unavailable { ref reason } if reason.contains(&status.to_string())),
            "HTTP {status} must not silently become not-applicable: {resolution:?}"
        );
    }
}

#[tokio::test]
async fn resolve_pr_description_marks_partial_merge_queue_fetch_unavailable() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/o/r/pulls/123"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"body":"first"}"#))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/o/r/pulls/124"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let (_temp, vcs) = vcs_for_pr_description_resolution_test();
    let env = CiEnvironment {
        buildkite_branch: Some("gh-readonly-queue/main/pr-123-pr-124-abc".to_owned()),
        ..Default::default()
    };

    let resolution = resolve_pr_description_with_github(
        "o/r",
        None,
        &env,
        &vcs,
        github_api_context_for_test(&server.uri(), Duration::from_secs(1)),
        Some("token"),
    )
    .await
    .expect("partial merge-queue failure becomes unavailable");

    assert!(
        matches!(resolution, PrDescriptionResolution::Unavailable { ref reason } if reason.contains("HTTP 500")),
        "unavailable result must preserve the GitHub failure reason: {resolution:?}"
    );
}

#[tokio::test]
async fn resolve_pr_description_fetches_pr_body_for_trunk_queue_branch() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/o/r/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"body":"BYPASS_FILE_SIZE=generated"}"#))
        .expect(1)
        .mount(&server)
        .await;
    let (_temp, vcs) = vcs_for_pr_description_resolution_test();
    let env = CiEnvironment {
        buildkite: true,
        buildkite_pull_request: Some("false".to_owned()),
        buildkite_branch: Some("trunk-merge/pr-42/550e8400-e29b-41d4-a716-446655440000".to_owned()),
        ..Default::default()
    };

    let resolution = resolve_pr_description_with_github(
        "o/r",
        None,
        &env,
        &vcs,
        github_api_context_for_test(&server.uri(), Duration::from_secs(1)),
        Some("token"),
    )
    .await
    .expect("trunk queue branch should resolve PR description directly");

    assert_eq!(
        resolution,
        PrDescriptionResolution::Resolved("BYPASS_FILE_SIZE=generated".to_owned())
    );
}

#[tokio::test]
async fn resolve_pr_description_treats_empty_pr_body_as_resolved() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/o/r/pulls/42"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"body":null}"#))
        .mount(&server)
        .await;
    let (_temp, vcs) = vcs_for_pr_description_resolution_test();

    let resolution = resolve_pr_description_with_github(
        "o/r",
        Some("42"),
        &CiEnvironment::default(),
        &vcs,
        github_api_context_for_test(&server.uri(), Duration::from_secs(1)),
        Some("token"),
    )
    .await
    .expect("empty body is still a resolved response");

    assert_eq!(resolution, PrDescriptionResolution::Resolved(String::new()));
}

#[test]
fn json_run_output_includes_pr_description_surface() {
    let output = json_run_output(&[], "not_applicable");
    assert_eq!(output["pr_description_surface"], "not_applicable");
    assert_eq!(output["results"], serde_json::json!([]));
}

// --- truncate_tool_output ---

#[test]
fn truncate_tool_output_short_message_passes_through_unchanged() {
    let short = "SyntaxError: unexpected token at (1:5)";
    let result = truncate_tool_output(short);
    // Short messages are returned as Borrowed — no allocation and no modification.
    assert_eq!(&*result, short);
    assert!(matches!(result, std::borrow::Cow::Borrowed(_)));
}

#[test]
fn truncate_tool_output_elides_middle_preserves_head_and_tail() {
    // Build a message with more lines than HEAD + TAIL.
    let extra = 5;
    let line_count = TRUNCATE_HEAD_LINES + TRUNCATE_TAIL_LINES + extra;
    let input: String = (1..=line_count)
        .map(|i| format!("error output line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let result = truncate_tool_output(&input);
    let output_lines: Vec<&str> = result.lines().collect();

    // HEAD + elision marker + TAIL lines total.
    assert_eq!(
        output_lines.len(),
        TRUNCATE_HEAD_LINES + 1 + TRUNCATE_TAIL_LINES,
        "expected head + elision marker + tail lines"
    );

    // First HEAD lines are preserved.
    for (i, line) in output_lines.iter().enumerate().take(TRUNCATE_HEAD_LINES) {
        assert!(
            line.contains(&format!("error output line {}", i + 1)),
            "head line {} must be preserved",
            i + 1
        );
    }

    // Elision marker is in the middle.
    let marker = output_lines[TRUNCATE_HEAD_LINES];
    assert!(
        marker.contains(&format!("{extra} line(s) elided")),
        "marker must report {extra} elided lines; got: {marker}"
    );

    // Last TAIL lines are preserved (the real error is here).
    let tail_start_line_num = line_count - TRUNCATE_TAIL_LINES + 1;
    for (i, line) in output_lines[TRUNCATE_HEAD_LINES + 1..]
        .iter()
        .enumerate()
        .take(TRUNCATE_TAIL_LINES)
    {
        let expected_num = tail_start_line_num + i;
        assert!(
            line.contains(&format!("error output line {expected_num}")),
            "tail line {expected_num} must be preserved"
        );
    }
}

#[test]
fn truncate_tool_output_preserves_all_lines_within_head_plus_tail_limit() {
    // Lines at exactly HEAD + TAIL should all be shown with no elision marker.
    let line_count = TRUNCATE_HEAD_LINES + TRUNCATE_TAIL_LINES;
    let input: String = (1..=line_count)
        .map(|i| format!("error output line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let result = truncate_tool_output(&input);
    let output_lines: Vec<&str> = result.lines().collect();

    assert_eq!(
        output_lines.len(),
        line_count,
        "all lines within head+tail limit should be shown without elision"
    );
    // No elision marker.
    assert!(
        !output_lines.iter().any(|l| l.contains("elided")),
        "no elision marker expected when lines fit within head+tail"
    );
}

#[test]
fn truncate_tool_output_clips_oversized_single_line() {
    // A single line far exceeding TRUNCATE_MAX_LINE_LEN (like prettier's full-file echo).
    let huge_line = "x".repeat(TRUNCATE_MAX_LINE_LEN * 10);
    let result = truncate_tool_output(&huge_line);
    let output_lines: Vec<&str> = result.lines().collect();

    // Single long line produces one clipped output line (no separate marker line).
    assert_eq!(
        output_lines.len(),
        1,
        "single long line produces one clipped output line"
    );

    // Content line ends with the ellipsis character and is within the char cap (+1 for '…').
    assert!(output_lines[0].ends_with('\u{2026}'), "clipped line must end with '…'");
    assert!(
        output_lines[0].chars().count() <= TRUNCATE_MAX_LINE_LEN + 1,
        "clipped line must not exceed TRUNCATE_MAX_LINE_LEN + 1 chars"
    );
}

#[test]
fn truncate_tool_output_does_not_affect_json_serialization() {
    // JSON output uses CheckResult directly (serde), never render_finding.
    // Verify the full message survives serde round-trip regardless of size.
    let huge_message = "x".repeat(TRUNCATE_MAX_LINE_LEN * 10);
    let results = vec![CheckResult {
        check_id: "fmt".to_owned(),
        findings: vec![Finding {
            fixable: false,
            severity: Severity::Error,
            message: huge_message.clone(),
            location: None,
            surface: None,
            remediations: vec![],
            suggested_fix: None,
        }],
    }];
    let json = serde_json::to_string(&results).expect("serialize to JSON");
    assert!(
        json.contains(&huge_message),
        "JSON output must contain the full untruncated message"
    );

    // Verify the human render of the same result clips the line.
    let human = render_human_results(
        &results,
        OutputStyle {
            level: ColorLevel::None,
        },
        Duration::from_secs(1),
    );
    assert!(
        !human.contains(&huge_message),
        "human output must NOT contain the full huge message"
    );
    assert!(
        human.contains('\u{2026}'),
        "human output must contain the ellipsis truncation marker"
    );
}

fn make_finding(severity: Severity, path: &str) -> Finding {
    Finding {
        fixable: false,
        severity,
        message: "test finding".to_owned(),
        location: Some(Location {
            path: PathBuf::from(path),
            line: None,
            column: None,
        }),
        surface: None,
        remediations: vec![],
        suggested_fix: None,
    }
}

fn make_finding_no_location(severity: Severity) -> Finding {
    Finding {
        fixable: false,
        severity,
        message: "no location".to_owned(),
        location: None,
        surface: None,
        remediations: vec![],
        suggested_fix: None,
    }
}

#[test]
fn compute_fix_plan_collects_error_and_warning_paths() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![
            make_finding(Severity::Error, "src/main.rs"),
            make_finding(Severity::Warning, "src/lib.rs"),
            make_finding(Severity::Info, "src/info.rs"),
        ],
    }];
    let plan = compute_fix_plan(&results, &[], &HashSet::new());
    assert_eq!(plan.checks.len(), 1);
    let check = &plan.checks[0];
    assert_eq!(check.check_id, "format/rust");
    assert_eq!(check.failing_files.len(), 2);
    assert!(check.failing_files.contains(&PathBuf::from("src/main.rs")));
    assert!(check.failing_files.contains(&PathBuf::from("src/lib.rs")));
    assert!(!check.failing_files.contains(&PathBuf::from("src/info.rs")));
}

#[test]
fn compute_fix_plan_deduplicates_paths() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![
            make_finding(Severity::Error, "src/main.rs"),
            make_finding(Severity::Error, "src/main.rs"),
            make_finding(Severity::Warning, "src/main.rs"),
        ],
    }];
    let plan = compute_fix_plan(&results, &[], &HashSet::new());
    assert_eq!(plan.checks[0].failing_files.len(), 1);
    assert_eq!(plan.checks[0].failing_files[0], PathBuf::from("src/main.rs"));
}

#[test]
fn compute_fix_plan_skips_checks_with_only_info() {
    let results = vec![CheckResult {
        check_id: "some-check".to_owned(),
        findings: vec![make_finding(Severity::Info, "src/main.rs")],
    }];
    let plan = compute_fix_plan(&results, &[], &HashSet::new());
    assert!(plan.checks.is_empty());
}

#[test]
fn compute_fix_plan_skips_findings_without_location() {
    let results = vec![CheckResult {
        check_id: "some-check".to_owned(),
        findings: vec![make_finding_no_location(Severity::Error)],
    }];
    let plan = compute_fix_plan(&results, &[], &HashSet::new());
    assert!(plan.checks.is_empty());
}

#[test]
fn compute_fix_plan_filters_by_paths() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![
            make_finding(Severity::Error, "src/foo.rs"),
            make_finding(Severity::Error, "tests/bar.rs"),
            make_finding(Severity::Error, "src/baz.rs"),
        ],
    }];
    let paths = vec![PathBuf::from("src")];
    let plan = compute_fix_plan(&results, &paths, &HashSet::new());
    assert_eq!(plan.checks.len(), 1);
    let files = &plan.checks[0].failing_files;
    assert_eq!(files.len(), 2);
    assert!(files.contains(&PathBuf::from("src/foo.rs")));
    assert!(files.contains(&PathBuf::from("src/baz.rs")));
    assert!(!files.contains(&PathBuf::from("tests/bar.rs")));
}

#[test]
fn compute_fix_plan_paths_filter_empties_check() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![make_finding(Severity::Error, "tests/bar.rs")],
    }];
    let paths = vec![PathBuf::from("src")];
    let plan = compute_fix_plan(&results, &paths, &HashSet::new());
    assert!(
        plan.checks.is_empty(),
        "check with all files filtered out should not appear"
    );
}

#[test]
fn compute_fix_plan_multiple_checks() {
    let results = vec![
        CheckResult {
            check_id: "format/rust".to_owned(),
            findings: vec![make_finding(Severity::Error, "src/a.rs")],
        },
        CheckResult {
            check_id: "format/oxc".to_owned(),
            findings: vec![make_finding(Severity::Warning, "src/b.ts")],
        },
        CheckResult {
            check_id: "lint/rust".to_owned(),
            findings: vec![make_finding(Severity::Info, "src/c.rs")],
        },
    ];
    let plan = compute_fix_plan(&results, &[], &HashSet::new());
    assert_eq!(plan.checks.len(), 2);
    let ids: Vec<&str> = plan.checks.iter().map(|c| c.check_id.as_str()).collect();
    assert!(ids.contains(&"format/rust"));
    assert!(ids.contains(&"format/oxc"));
    assert!(!ids.contains(&"lint/rust"));
}

#[test]
fn compute_fix_plan_dirty_paths_partitions_into_dirty_skipped() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![
            make_finding(Severity::Error, "src/clean.rs"),
            make_finding(Severity::Error, "src/dirty.rs"),
        ],
    }];
    let dirty: HashSet<PathBuf> = [PathBuf::from("src/dirty.rs")].into_iter().collect();
    let plan = compute_fix_plan(&results, &[], &dirty);
    assert_eq!(plan.checks.len(), 1);
    let check = &plan.checks[0];
    assert_eq!(check.failing_files, vec![PathBuf::from("src/clean.rs")]);
    assert_eq!(check.dirty_skipped, vec![PathBuf::from("src/dirty.rs")]);
}

#[test]
fn compute_fix_plan_all_dirty_check_still_appears_with_empty_failing_files() {
    // When all failing files are dirty, the check entry still appears so the
    // user can see what was skipped (rather than silently producing no output).
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![make_finding(Severity::Error, "src/dirty.rs")],
    }];
    let dirty: HashSet<PathBuf> = [PathBuf::from("src/dirty.rs")].into_iter().collect();
    let plan = compute_fix_plan(&results, &[], &dirty);
    assert_eq!(plan.checks.len(), 1);
    let check = &plan.checks[0];
    assert!(check.failing_files.is_empty());
    assert_eq!(check.dirty_skipped, vec![PathBuf::from("src/dirty.rs")]);
}

#[test]
fn compute_fix_plan_empty_dirty_set_does_not_filter() {
    // An empty dirty_paths (allow_dirty=true default) never moves files to dirty_skipped.
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![make_finding(Severity::Error, "src/lib.rs")],
    }];
    let plan = compute_fix_plan(&results, &[], &HashSet::new());
    assert_eq!(plan.checks[0].failing_files, vec![PathBuf::from("src/lib.rs")]);
    assert!(plan.checks[0].dirty_skipped.is_empty());
}

// --- still_failing_from_verify tests (T8) ---

#[test]
fn still_failing_from_verify_empty_results() {
    let map = still_failing_from_verify(&[]);
    assert!(map.is_empty());
}

#[test]
fn still_failing_from_verify_splits_error_and_warning_paths() {
    // Error → error_files; Warning → warning_only_files; Info → excluded entirely.
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![
            make_finding(Severity::Error, "src/main.rs"),
            make_finding(Severity::Warning, "src/lib.rs"),
            make_finding(Severity::Info, "src/info.rs"), // excluded
        ],
    }];
    let map = still_failing_from_verify(&results);
    assert_eq!(map.len(), 1);
    let sf = &map["format/rust"];
    assert_eq!(sf.error_files, vec![PathBuf::from("src/main.rs")]);
    assert_eq!(sf.warning_only_files, vec![PathBuf::from("src/lib.rs")]);
    assert!(!sf.error_files.contains(&PathBuf::from("src/info.rs")));
    assert!(!sf.warning_only_files.contains(&PathBuf::from("src/info.rs")));
}

#[test]
fn still_failing_from_verify_skips_findings_with_no_location() {
    let results = vec![CheckResult {
        check_id: "some-check".to_owned(),
        findings: vec![make_finding_no_location(Severity::Error)],
    }];
    let map = still_failing_from_verify(&results);
    // No location → no path → nothing in the map.
    assert!(map.is_empty());
}

#[test]
fn still_failing_from_verify_error_beats_warning_for_same_file() {
    // A file with both Error and Warning findings must land in error_files only.
    let results = vec![CheckResult {
        check_id: "lint/oxc".to_owned(),
        findings: vec![
            make_finding(Severity::Error, "src/foo.ts"),
            make_finding(Severity::Warning, "src/foo.ts"), // same file, lower severity
        ],
    }];
    let map = still_failing_from_verify(&results);
    let sf = &map["lint/oxc"];
    assert_eq!(sf.error_files, vec![PathBuf::from("src/foo.ts")], "error wins");
    assert!(sf.warning_only_files.is_empty(), "must not appear in warning bucket");
}

#[test]
fn still_failing_from_verify_groups_by_check_id() {
    let results = vec![
        CheckResult {
            check_id: "format/rust".to_owned(),
            findings: vec![make_finding(Severity::Error, "src/a.rs")],
        },
        CheckResult {
            check_id: "lint/oxc".to_owned(),
            findings: vec![make_finding(Severity::Error, "src/b.ts")],
        },
    ];
    let map = still_failing_from_verify(&results);
    assert_eq!(map.len(), 2);
    assert_eq!(map["format/rust"].error_files, vec![PathBuf::from("src/a.rs")]);
    assert_eq!(map["lint/oxc"].error_files, vec![PathBuf::from("src/b.ts")]);
}

#[test]
fn still_failing_from_verify_info_only_check_excluded() {
    // A check that only has Info findings after verify should not appear in the map.
    let results = vec![CheckResult {
        check_id: "some-check".to_owned(),
        findings: vec![make_finding(Severity::Info, "src/foo.rs")],
    }];
    let map = still_failing_from_verify(&results);
    assert!(map.is_empty());
}

#[test]
fn still_failing_from_verify_warning_only_check_is_advisory() {
    // A check where ALL findings are Warning (e.g. lint/oxc in flunge T112) should
    // appear only in warning_only_files, never in error_files.
    let results = vec![CheckResult {
        check_id: "lint/oxc".to_owned(),
        findings: vec![
            make_finding(Severity::Warning, "frontend/src/LivePage.tsx"),
            make_finding(Severity::Warning, "frontend/src/api/v2.ts"),
        ],
    }];
    let map = still_failing_from_verify(&results);
    let sf = &map["lint/oxc"];
    assert!(sf.error_files.is_empty(), "no blocking errors");
    assert_eq!(sf.warning_only_files.len(), 2);
    assert!(
        sf.warning_only_files
            .contains(&PathBuf::from("frontend/src/LivePage.tsx"))
    );
    assert!(sf.warning_only_files.contains(&PathBuf::from("frontend/src/api/v2.ts")));
}

// --- distinct_applied_files: multi-pass dedup ---

fn make_fix_outcome(invocation_id: &str, applied: &[&str]) -> FixInvocationOutcome {
    FixInvocationOutcome {
        invocation_id: invocation_id.to_owned(),
        applied: applied.iter().map(PathBuf::from).collect(),
        per_file_errors: Vec::new(),
        error: None,
    }
}

#[test]
fn distinct_applied_files_deduplicates_across_passes() {
    // Simulates a 3-pass run:
    // Pass 1: 3 files fixed.
    // Pass 2: 1 file fixed again (non-idempotent formatter).
    // Pass 3: terminating no-op convergence pass (empty applied).
    let outcomes = vec![
        make_fix_outcome("format", &["src/a.ts", "src/b.ts", "src/c.ts"]),
        make_fix_outcome("format", &["src/b.ts"]),
        make_fix_outcome("format", &[]),
    ];
    let distinct = distinct_applied_files(&outcomes);
    assert_eq!(
        distinct.len(),
        3,
        "should count 3 distinct files, not 4 (pass1+pass2 sum)"
    );
    assert!(distinct.contains(&PathBuf::from("src/a.ts")));
    assert!(distinct.contains(&PathBuf::from("src/b.ts")));
    assert!(distinct.contains(&PathBuf::from("src/c.ts")));
}

#[test]
fn distinct_applied_files_empty_when_all_passes_are_noop() {
    // A fix run that never applied anything (already clean).
    let outcomes = vec![make_fix_outcome("format", &[]), make_fix_outcome("format", &[])];
    let distinct = distinct_applied_files(&outcomes);
    assert!(distinct.is_empty());
}

#[test]
fn distinct_applied_files_single_pass_unchanged() {
    let outcomes = vec![make_fix_outcome("format", &["src/a.rs", "src/b.rs"])];
    let distinct = distinct_applied_files(&outcomes);
    assert_eq!(distinct.len(), 2);
}

#[test]
fn distinct_applied_files_noop_convergence_pass_does_not_affect_count() {
    // The terminating convergence pass has an empty `applied` list.
    // distinct_applied_files must not add a phantom entry for it.
    let outcomes = vec![
        make_fix_outcome("format", &["src/foo.ts", "src/bar.ts"]),
        make_fix_outcome("format", &[]), // convergence pass
    ];
    let distinct = distinct_applied_files(&outcomes);
    assert_eq!(distinct.len(), 2, "convergence no-op pass must not inflate the count");
}

// --- render_fix_results regression tests (T112 / fix reporter accuracy) ---

fn make_plain_style() -> OutputStyle {
    OutputStyle {
        level: ColorLevel::None,
    }
}

fn make_fix_plan_for(check_id: &str, failing_files: &[&str]) -> FixPlan {
    FixPlan {
        checks: vec![FixCheckPlan {
            check_id: check_id.to_owned(),
            failing_files: failing_files.iter().map(PathBuf::from).collect(),
            dirty_skipped: vec![],
        }],
    }
}

#[test]
fn render_fix_results_empty_applied_with_error_residue_no_contradiction() {
    // Scenario: fixer applied nothing (no auto-fixable violations), but re-verify
    // reports error-severity findings. The old code printed BOTH "nothing to fix"
    // AND "still failing" for the same check — this test asserts that contradiction
    // is gone and only the accurate message appears.
    let plan = make_fix_plan_for("lint/check", &["src/a.rs"]);
    let outcomes = std::collections::BTreeMap::from([(
        "lint/check".to_owned(),
        vec![make_fix_outcome("lint/check", &[])], // fixer applied nothing
    )]);
    let verify = vec![CheckResult {
        check_id: "lint/check".to_owned(),
        findings: vec![make_finding(Severity::Error, "src/a.rs")],
    }];
    let output = render_fix_results(
        &plan,
        &outcomes,
        Some(&verify),
        make_plain_style(),
        Duration::from_secs(1),
    );

    assert!(
        !output.contains("nothing to fix"),
        "must not say 'nothing to fix' when errors are still failing: {output}"
    );
    assert!(
        output.contains("no auto-fixable violations"),
        "must report non-auto-fixable accurately: {output}"
    );
    assert!(
        output.contains("still failing"),
        "must mention that violations are still failing: {output}"
    );
    // Summary must count 1 still-failing, not 2 (double-counting regression).
    assert!(
        output.contains("1 still failing"),
        "summary must report 1 still failing (not double-counted): {output}"
    );
    assert!(
        !output.contains("2 still failing"),
        "summary must not double-count still failing: {output}"
    );
}

#[test]
fn render_fix_results_empty_applied_with_warning_only_residue() {
    // Scenario (T112 flunge case): fixer applied nothing, re-verify reports only
    // Warning-severity findings (non-blocking). Should NOT say "still failing" or
    // "nothing to fix" — should say warnings remain (non-blocking).
    let plan = make_fix_plan_for("lint/oxc", &["frontend/src/LivePage.tsx"]);
    let outcomes = std::collections::BTreeMap::from([(
        "lint/oxc".to_owned(),
        vec![make_fix_outcome("lint/oxc", &[])], // fixer applied nothing
    )]);
    let verify = vec![CheckResult {
        check_id: "lint/oxc".to_owned(),
        findings: vec![
            make_finding(Severity::Warning, "frontend/src/LivePage.tsx"),
            make_finding(Severity::Warning, "frontend/src/api/v2.ts"),
        ],
    }];
    let output = render_fix_results(
        &plan,
        &outcomes,
        Some(&verify),
        make_plain_style(),
        Duration::from_secs(1),
    );

    assert!(
        !output.contains("nothing to fix"),
        "must not say 'nothing to fix' when warnings remain: {output}"
    );
    // The summary line contains "0 still failing" — check that no per-file line uses "still failing".
    assert!(
        !output.contains("still failing frontend/"),
        "warning-only residue must not produce per-file 'still failing' lines: {output}"
    );
    assert!(
        output.contains("non-blocking"),
        "must mark warning residue as non-blocking: {output}"
    );
    // Summary must report 2 warnings remaining, not 4 (double-counting regression).
    assert!(
        output.contains("2 warning(s) remaining (non-blocking)"),
        "summary must report 2 warnings remaining (not double-counted): {output}"
    );
    assert!(
        !output.contains("4 warning(s) remaining"),
        "summary must not double-count warnings: {output}"
    );
}

#[test]
fn render_fix_results_truly_clean_says_nothing_to_fix() {
    // Scenario: fixer applied nothing, re-verify finds nothing → genuinely clean.
    // The "nothing to fix" message should appear.
    let plan = make_fix_plan_for("format/rust", &["src/main.rs"]);
    let outcomes =
        std::collections::BTreeMap::from([("format/rust".to_owned(), vec![make_fix_outcome("format/rust", &[])])]);
    // Empty verify results → nothing still failing.
    let verify: Vec<CheckResult> = vec![];
    let output = render_fix_results(
        &plan,
        &outcomes,
        Some(&verify),
        make_plain_style(),
        Duration::from_secs(1),
    );

    assert!(
        output.contains("nothing to fix"),
        "genuinely clean check must say 'nothing to fix': {output}"
    );
}

#[test]
fn render_fix_results_error_residue_after_apply_shown_as_still_failing() {
    // Scenario: fixer DID apply changes to a file but re-verify still reports an
    // error on that same file. It should appear as "still failing", not "fixed".
    let plan = make_fix_plan_for("format/rust", &["src/a.rs"]);
    let outcomes = std::collections::BTreeMap::from([(
        "format/rust".to_owned(),
        vec![make_fix_outcome("format/rust", &["src/a.rs"])], // fixer touched the file
    )]);
    let verify = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![make_finding(Severity::Error, "src/a.rs")], // still failing
    }];
    let output = render_fix_results(
        &plan,
        &outcomes,
        Some(&verify),
        make_plain_style(),
        Duration::from_secs(1),
    );

    assert!(
        output.contains("still failing src/a.rs"),
        "applied but still-error file must say 'still failing': {output}"
    );
    // The summary always says "N file(s) fixed" — check no per-file "fixed" line appears for the still-failing file.
    assert!(
        !output.contains("fixed src/a.rs"),
        "must not say 'fixed' for a still-failing file: {output}"
    );
}

#[test]
fn render_fix_results_warning_residue_after_apply_shown_as_non_blocking() {
    // Scenario: fixer applied changes to a file but re-verify reports only warnings.
    // Should show as non-blocking, not "still failing".
    let plan = make_fix_plan_for("lint/oxc", &["src/a.ts"]);
    let outcomes = std::collections::BTreeMap::from([(
        "lint/oxc".to_owned(),
        vec![make_fix_outcome("lint/oxc", &["src/a.ts"])], // fixer touched the file
    )]);
    let verify = vec![CheckResult {
        check_id: "lint/oxc".to_owned(),
        findings: vec![make_finding(Severity::Warning, "src/a.ts")], // warning-only residue
    }];
    let output = render_fix_results(
        &plan,
        &outcomes,
        Some(&verify),
        make_plain_style(),
        Duration::from_secs(1),
    );

    // The summary always shows "0 still failing" — check no per-file "still failing" line appears.
    assert!(
        !output.contains("still failing src/a.ts"),
        "warning-only residue on an applied file must not produce a per-file 'still failing' line: {output}"
    );
    assert!(
        output.contains("non-blocking"),
        "warning residue on an applied file must be marked non-blocking: {output}"
    );
}

// ── fixability advertising (per-finding marker + run-summary hint) ────────────

fn make_fixable_finding(severity: Severity, path: &str) -> Finding {
    Finding {
        fixable: true,
        severity,
        message: "test finding".to_owned(),
        location: Some(Location {
            path: PathBuf::from(path),
            line: None,
            column: None,
        }),
        surface: None,
        remediations: vec!["Run `checkleft fix` to apply this automatically.".to_owned()],
        suggested_fix: None,
    }
}

#[test]
fn human_output_marks_fixable_finding_with_remediation_bullet() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![make_fixable_finding(Severity::Error, "src/main.rs")],
    }];
    let output = render_human_results(&results, make_plain_style(), Duration::from_secs(1));
    assert!(
        output.contains("checkleft fix"),
        "fixable finding must carry a `checkleft fix` remediation bullet: {output}"
    );
}

#[test]
fn human_output_summary_hint_absent_when_no_findings_fixable() {
    let results = vec![CheckResult {
        check_id: "typo".to_owned(),
        findings: vec![make_finding(Severity::Error, "docs/CHECKS.toml")],
    }];
    let output = render_human_results(&results, make_plain_style(), Duration::from_secs(1));
    assert!(
        !output.contains("auto-fixable"),
        "no findings are fixable, so no fixability hint should appear: {output}"
    );
}

#[test]
fn human_output_summary_hint_reports_partial_fixability() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![
            make_fixable_finding(Severity::Error, "src/main.rs"),
            make_finding(Severity::Error, "src/lib.rs"),
        ],
    }];
    let output = render_human_results(&results, make_plain_style(), Duration::from_secs(1));
    assert!(
        output.contains("1 of 2 findings are auto-fixable — run `checkleft fix` to apply."),
        "partial fixability must report an exact count: {output}"
    );
}

#[test]
fn human_output_summary_hint_reports_all_fixable() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![
            make_fixable_finding(Severity::Error, "src/main.rs"),
            make_fixable_finding(Severity::Warning, "src/lib.rs"),
        ],
    }];
    let output = render_human_results(&results, make_plain_style(), Duration::from_secs(1));
    assert!(
        output.contains("all findings auto-fixable — run `checkleft fix` to apply."),
        "when every finding is fixable, the hint must say so without a count: {output}"
    );
}

#[test]
fn render_human_footer_matches_results_fixability_hint() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![make_fixable_finding(Severity::Error, "src/main.rs")],
    }];
    let footer = render_human_footer(&results, make_plain_style(), Duration::from_secs(1));
    assert!(
        footer.contains("all findings auto-fixable — run `checkleft fix` to apply."),
        "the interactive footer must advertise fixability identically to the non-interactive path: {footer}"
    );
}

#[test]
fn json_output_serializes_fixable_field_per_finding() {
    let results = vec![CheckResult {
        check_id: "format/rust".to_owned(),
        findings: vec![
            make_fixable_finding(Severity::Error, "src/main.rs"),
            make_finding(Severity::Error, "src/lib.rs"),
        ],
    }];
    let json = serde_json::to_string(&results).expect("serialize");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("parse");
    let findings = parsed[0]["findings"].as_array().expect("findings array");
    assert_eq!(findings[0]["fixable"], serde_json::Value::Bool(true));
    assert_eq!(findings[1]["fixable"], serde_json::Value::Bool(false));
}

/// Scoped attach must put only the tip message on the leakage surface
/// (`commit_description`) while keeping the full `base..HEAD` range on the
/// BYPASS surface (`bypass_commit_descriptions`). Intermediate historical
/// messages that mention boss-isms or carry BYPASS must not pollute the tip.
#[tokio::test]
async fn attach_description_context_splits_tip_leakage_from_range_bypass() {
    use std::fs;
    use std::process::Command;

    use checkleft::change_detection::ChangePlan;
    use checkleft::change_detection::scenario::Scenario;
    use checkleft::input::ChangeSet;
    use checkleft::vcs::Vcs;
    use tempfile::tempdir;

    fn run_git(root: &std::path::Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn git_output(root: &std::path::Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(output.status.success());
        String::from_utf8(output.stdout).expect("utf-8").trim().to_owned()
    }

    let temp = tempdir().expect("temp dir");
    test_git::init_repo_with_branch(temp.path(), "main");
    run_git(temp.path(), &["config", "user.email", "test@checkleft.example"]);
    run_git(temp.path(), &["config", "user.name", "Checkleft Test"]);

    fs::write(temp.path().join("base.txt"), "base\n").expect("write base");
    run_git(temp.path(), &["add", "base.txt"]);
    run_git(temp.path(), &["commit", "-m", "initial"]);
    let base_sha = git_output(temp.path(), &["rev-parse", "HEAD"]);

    run_git(temp.path(), &["checkout", "-b", "pr-branch"]);

    // Intermediate content commit: boss-ism leakage + a BYPASS directive.
    fs::write(temp.path().join("design.md"), "design\n").expect("write design");
    run_git(temp.path(), &["add", "design.md"]);
    run_git(
        temp.path(),
        &[
            "commit",
            "-m",
            "docs: record the operator refutation of PATH shims\n\nFold ZZ3718 into the design.\n\nBYPASS_FILE_SIZE=Intentionally large fixture for the spike.",
        ],
    );

    // Clean tip (simulates a later amend / empty jj WC commit with a clean message).
    run_git(
        temp.path(),
        &[
            "commit",
            "--allow-empty",
            "-m",
            "docs: design Codex as a first-class agent driver",
        ],
    );

    let vcs = Vcs::detect(temp.path()).expect("detect vcs");
    let plan = ChangePlan::Scoped {
        base_sha,
        scenario: Scenario::PullRequest {
            base_branch: "main".to_owned(),
        },
    };
    let env = CiEnvironment::default();

    let attached = super::attach_description_context(ChangeSet::default(), &vcs, &env, &plan)
        .await
        .expect("attach description context");

    assert_eq!(
        attached.commit_description.as_deref(),
        Some("docs: design Codex as a first-class agent driver"),
        "leakage surface must be tip-only; got {:?}",
        attached.commit_description
    );
    assert!(
        !attached
            .commit_description
            .as_deref()
            .unwrap_or("")
            .contains("the operator"),
        "tip leakage surface must not include historical 'the operator'"
    );
    assert!(
        !attached.commit_description.as_deref().unwrap_or("").contains("ZZ3718"),
        "tip leakage surface must not include historical work-item id"
    );

    let range = attached
        .bypass_commit_descriptions
        .as_deref()
        .expect("scoped plan must populate bypass range");
    assert!(
        range.contains("BYPASS_FILE_SIZE="),
        "BYPASS in a non-tip content commit must remain visible on the bypass surface; got: {range:?}"
    );
    assert!(
        range.contains("the operator") && range.contains("ZZ3718"),
        "full range should still include historical messages for BYPASS context; got: {range:?}"
    );
    assert_eq!(
        attached.bypass_reason("BYPASS_FILE_SIZE").as_deref(),
        Some("Intentionally large fixture for the spike."),
        "bypass_reason must resolve directives from the full-range surface"
    );
}

// ── changeset_from_plan: "could not determine what changed" must be an error ──
//
// `ChangePlan::Empty` means checkleft could not determine what changed (never
// "there were no changes" — that's a `Scoped` plan with a zero-length
// changeset, covered separately below). Each `EmptyReason` must surface as a
// `ChangesetUndetermined` naming that reason, mapped by `exit_code_for_error`
// to a distinct, non-zero exit code.

mod changeset_undetermined {
    use std::fs;
    use std::process::Command;

    use checkleft::change_detection::base::EmptyReason;
    use checkleft::change_detection::environment::CiEnvironment;
    use checkleft::change_detection::{ChangeOverrides, ChangePlan, ChangesetUndetermined, resolve_change_plan};
    use checkleft::vcs::{GithubApiTimeout, Vcs};
    use tempfile::tempdir;

    fn git(root: &std::path::Path, args: &[&str]) {
        let out = Command::new("git").args(args).current_dir(root).output().expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_out(root: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(root).output().expect("git");
        assert!(out.status.success());
        String::from_utf8(out.stdout).expect("utf-8").trim().to_owned()
    }

    fn init_repo(default_branch: &str) -> tempfile::TempDir {
        let dir = tempdir().expect("tempdir");
        test_git::init_repo_with_branch(dir.path(), default_branch);
        git(dir.path(), &["config", "user.email", "test@checkleft.example"]);
        git(dir.path(), &["config", "user.name", "Checkleft Test"]);
        dir
    }

    fn commit(root: &std::path::Path, name: &str, content: &str, msg: &str) -> String {
        fs::write(root.join(name), content).expect("write file");
        git(root, &["add", name]);
        git(root, &["commit", "-m", msg]);
        git_out(root, &["rev-parse", "HEAD"])
    }

    fn auto() -> ChangeOverrides {
        ChangeOverrides {
            all: false,
            base_ref: None,
            default_branch: None,
        }
    }

    /// Requirement 1 (Done definition): a genuinely empty diff — a `Scoped`
    /// plan whose changeset happens to be empty — is unaffected by this fix
    /// and must still resolve `Ok` with no changed files.
    #[test]
    fn genuinely_empty_diff_stays_ok_not_undetermined() {
        let dir = init_repo("main");
        let head = commit(dir.path(), "base.txt", "base\n", "initial");
        let vcs = Vcs::detect(dir.path()).expect("detect vcs");
        let plan = ChangePlan::Scoped {
            base_sha: head,
            scenario: checkleft::change_detection::scenario::Scenario::Local,
        };

        let changeset = super::super::changeset_from_plan(&vcs, &plan).expect("genuinely empty diff must be Ok");
        assert!(
            changeset.changed_files.is_empty(),
            "base_sha == HEAD must yield zero changed files"
        );
    }

    /// Reason 1/2: no merge base (root commit / unrelated histories). Fixture:
    /// an orphan branch sharing no history with `main`.
    #[test]
    fn no_merge_base_reports_reason_and_distinct_exit_code() {
        let dir = init_repo("main");
        commit(dir.path(), "base.txt", "base\n", "A: base on main");
        git(dir.path(), &["checkout", "--orphan", "feature"]);
        git(dir.path(), &["rm", "-rf", "--cached", "."]);
        std::fs::remove_file(dir.path().join("base.txt")).ok();
        commit(dir.path(), "feature.rs", "fn feature() {}\n", "X: orphan root");

        let vcs = Vcs::detect(dir.path()).expect("detect vcs");
        let env = CiEnvironment {
            github_actions: true,
            github_event_name: Some("pull_request".to_owned()),
            github_base_ref: Some("main".to_owned()),
            ci: true,
            ..Default::default()
        };
        let plan = resolve_change_plan(&env, &vcs, &auto()).expect("resolve_change_plan");
        assert_eq!(
            plan,
            ChangePlan::Empty {
                reason: EmptyReason::NoMergeBase
            }
        );

        let err = super::super::changeset_from_plan(&vcs, &plan).expect_err("must not silently pass");
        let undetermined = err
            .downcast_ref::<ChangesetUndetermined>()
            .expect("error must be ChangesetUndetermined");
        assert_eq!(undetermined.reason, EmptyReason::NoMergeBase);
        let message = err.to_string();
        assert!(
            message.contains("no common ancestor"),
            "message must name the specific reason: {message}"
        );

        let code = super::super::exit_code_for_error(&err);
        assert_eq!(code, super::super::EXIT_CHANGESET_UNDETERMINED);
        assert_ne!(
            code,
            super::super::EXIT_CHECKS_FAILED,
            "'could not determine changes' must use a different exit code than 'checks found problems'"
        );
    }

    /// Reason 2/2: detached HEAD with no accessible parent commit. Fixture: an
    /// orphan root commit, checked out detached.
    #[test]
    fn detached_head_no_parent_reports_reason_and_distinct_exit_code() {
        let dir = init_repo("main");
        commit(dir.path(), "base.txt", "base\n", "A: base on main");
        git(dir.path(), &["checkout", "--orphan", "orphan"]);
        git(dir.path(), &["rm", "-rf", "--cached", "."]);
        std::fs::remove_file(dir.path().join("base.txt")).ok();
        commit(dir.path(), "z.txt", "z\n", "Z: orphan root");
        let root_commit = git_out(dir.path(), &["rev-parse", "HEAD"]);
        git(dir.path(), &["checkout", &root_commit]);

        let vcs = Vcs::detect(dir.path()).expect("detect vcs");
        let plan = resolve_change_plan(&CiEnvironment::default(), &vcs, &auto()).expect("resolve_change_plan");
        assert_eq!(
            plan,
            ChangePlan::Empty {
                reason: EmptyReason::DetachedHeadNoParent
            }
        );

        let err = super::super::changeset_from_plan(&vcs, &plan).expect_err("must not silently pass");
        let undetermined = err
            .downcast_ref::<ChangesetUndetermined>()
            .expect("error must be ChangesetUndetermined");
        assert_eq!(undetermined.reason, EmptyReason::DetachedHeadNoParent);
        let message = err.to_string();
        assert!(
            message.contains("detached") || message.contains("parent"),
            "message must name the specific reason: {message}"
        );

        let code = super::super::exit_code_for_error(&err);
        assert_eq!(code, super::super::EXIT_CHANGESET_UNDETERMINED);
        assert_ne!(code, super::super::EXIT_CHECKS_FAILED);
    }

    /// An unresolvable `--base-ref` override must also be reported as
    /// "could not determine what changed", not a generic error indistinguishable
    /// from "checks found problems".
    #[test]
    fn unresolvable_base_ref_override_is_changeset_undetermined() {
        let dir = init_repo("main");
        commit(dir.path(), "base.txt", "base\n", "initial");
        // A second, disconnected root commit: "totally-unrelated" shares no
        // history with HEAD, so `git merge-base` returns nothing for it.
        git(dir.path(), &["checkout", "--orphan", "unrelated"]);
        git(dir.path(), &["rm", "-rf", "--cached", "."]);
        std::fs::remove_file(dir.path().join("base.txt")).ok();
        commit(dir.path(), "u.txt", "u\n", "unrelated root");
        git(dir.path(), &["checkout", "main"]);

        let vcs = Vcs::detect(dir.path()).expect("detect vcs");
        let overrides = ChangeOverrides {
            all: false,
            base_ref: Some("unrelated".to_owned()),
            default_branch: None,
        };
        let err = resolve_change_plan(&CiEnvironment::default(), &vcs, &overrides)
            .expect_err("unresolvable --base-ref must error, not silently mis-scope");
        let undetermined = err
            .downcast_ref::<ChangesetUndetermined>()
            .expect("error must be ChangesetUndetermined");
        assert_eq!(undetermined.reason, EmptyReason::NoMergeBase);
        assert!(
            err.to_string().contains("--base-ref `unrelated`"),
            "message must name the offending --base-ref value: {}",
            err
        );

        let code = super::super::exit_code_for_error(&err);
        assert_eq!(code, super::super::EXIT_CHANGESET_UNDETERMINED);
    }

    /// `exit_code_for_error` must map `ChangesetUndetermined` to a code distinct
    /// from both success and the generic-failure code any other error gets.
    #[test]
    fn exit_code_for_error_distinguishes_undetermined_from_generic_failure() {
        let undetermined: anyhow::Error = ChangesetUndetermined {
            reason: EmptyReason::NoMergeBase,
            detail: None,
        }
        .into();
        assert_eq!(
            super::super::exit_code_for_error(&undetermined),
            super::super::EXIT_CHANGESET_UNDETERMINED
        );

        let generic = anyhow::anyhow!("some other failure");
        assert_eq!(super::super::exit_code_for_error(&generic), 1);

        assert_ne!(
            super::super::EXIT_CHANGESET_UNDETERMINED,
            super::super::EXIT_CHECKS_FAILED,
            "the 'could not determine changes' code must differ from the 'checks found problems' code"
        );
    }

    #[test]
    fn exit_code_for_error_treats_github_timeout_as_input_unavailable() {
        let timeout: anyhow::Error = GithubApiTimeout::new("fetching PR description").into();

        assert_eq!(
            super::super::exit_code_for_error(&timeout),
            super::super::EXIT_CHANGESET_UNDETERMINED
        );
    }
}
