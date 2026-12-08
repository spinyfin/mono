//! Coordinator-session rendering tests for `cost_cmds`. Kept out of
//! `cost_cmds.rs` so that file stays under the monorepo `max_lines` budget.

use super::*;

#[test]
fn unreadable_only_session_is_unknown_in_text_and_json() {
    let label = boss_protocol::coordinator_session_label("short-session");
    let report: TopCostReport = serde_json::from_value(serde_json::json!({
        "since_epoch_s":0,"until_epoch_s":3600,"limit":10,"rows":[],
        "excluded_unmeasured_count":1,"generated_at_epoch_s":3600,
        "pricing_gaps":[], "truncated":false, "unmeasured_coordinator":[{
            "execution_id":"coordinator:short-session", "label":label,
            "status":"active", "reason":"Transcript unreadable"
        }]
    }))
    .unwrap();
    let text = format_unmeasured_coordinators(&report);
    assert!(text.contains("Coordinator session short-session"));
    assert!(text.contains("usage UNKNOWN, not ranked and not counted as zero"));
    assert!(text.contains("Transcript unreadable"));
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["unmeasured_coordinator"][0]["label"], label);
    assert_eq!(json["unmeasured_coordinator"][0]["reason"], "Transcript unreadable");
    assert_eq!(json["rows"], serde_json::json!([]));
    assert!(json["unmeasured_coordinator"][0].get("total_tokens").is_none());
    let mut without_reason = report;
    without_reason.unmeasured_coordinator[0].reason = None;
    let text = format_unmeasured_coordinators(&without_reason);
    assert!(text.contains("usage UNKNOWN, not ranked and not counted as zero"));
    assert!(!text.contains("Transcript unreadable"));
    let json = serde_json::to_value(&without_reason).unwrap();
    assert!(json["unmeasured_coordinator"][0]["reason"].is_null());
    assert!(json["unmeasured_coordinator"][0].get("total_tokens").is_none());
}

#[test]
fn classify_runs_list_owner_passes_canonical_non_task_ids() {
    assert_eq!(classify_runs_list_owner("42"), RunsListOwnerSelector::Friendly);
    assert_eq!(classify_runs_list_owner("t12"), RunsListOwnerSelector::Friendly);
    assert_eq!(classify_runs_list_owner("acme/7"), RunsListOwnerSelector::Friendly);
    assert_eq!(
        classify_runs_list_owner("task_abc"),
        RunsListOwnerSelector::Canonical("task_abc".into())
    );
    assert_eq!(
        classify_runs_list_owner("comment_owner_1"),
        RunsListOwnerSelector::Canonical("comment_owner_1".into())
    );
    assert_eq!(
        classify_runs_list_owner("auto_owner_1"),
        RunsListOwnerSelector::Canonical("auto_owner_1".into())
    );
    assert_eq!(
        classify_runs_list_owner("cmp_owner_1"),
        RunsListOwnerSelector::Canonical("cmp_owner_1".into())
    );
}

#[test]
fn resolve_runs_list_window_defaults_to_24h_when_unscoped() {
    let (since, until) = resolve_runs_list_window(None, None, false).unwrap();
    assert_eq!(until.unwrap() - since.unwrap(), 86_400);
}

#[test]
fn resolve_runs_list_window_keeps_explicit_since() {
    let (since, until) = resolve_runs_list_window(Some("7d"), None, false).unwrap();
    assert_eq!(until.unwrap() - since.unwrap(), 7 * 86_400);
}

#[test]
fn resolve_runs_list_window_with_work_item_and_no_since_is_unbounded() {
    let (since, until) = resolve_runs_list_window(None, None, true).unwrap();
    assert_eq!((since, until), (None, None));
}

#[test]
fn resolve_runs_list_window_until_only_with_work_item() {
    let (since, until) = resolve_runs_list_window(None, Some("2026-07-01T00:00:00Z"), true).unwrap();
    assert_eq!(since, None);
    assert_eq!(until, Some(1_782_864_000));
}

#[test]
fn resolve_runs_list_window_until_only_without_work_item_anchors_24h_to_until() {
    let (since, until) = resolve_runs_list_window(None, Some("1h"), false).unwrap();
    assert_eq!(until.unwrap() - since.unwrap(), 86_400);

    let (since_older, until_older) = resolve_runs_list_window(None, Some("2d"), false).unwrap();
    assert_eq!(until_older.unwrap() - since_older.unwrap(), 86_400);
}

#[test]
fn runs_list_cli_rejects_limit_zero() {
    let err = Cli::try_parse_from(["boss", "runs", "list", "--limit", "0"]).unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("must be at least 1"),
        "expected --limit 0 to be rejected, got: {text}"
    );
}

#[test]
fn runs_list_cli_parses_canonical_non_task_work_item() {
    let cli = Cli::try_parse_from([
        "boss",
        "runs",
        "list",
        "--work-item",
        "comment_owner_1",
        "--kind",
        "answer_agent",
    ])
    .expect("canonical owner id is accepted");
    let Commands::Runs {
        command: RunsCommand::List(args),
    } = cli.command
    else {
        panic!("expected RunsCommand::List");
    };
    assert_eq!(args.work_item.as_deref(), Some("comment_owner_1"));
    assert_eq!(args.kind.as_deref(), Some("answer_agent"));
}

#[test]
fn runs_list_cli_parses_filters_and_help_cross_references() {
    use clap::CommandFactory;
    let cli = Cli::try_parse_from([
        "boss",
        "runs",
        "list",
        "--since",
        "14d",
        "--until",
        "1d",
        "--driver",
        "agy",
        "--kind",
        "task_implementation",
        "--status",
        "failed",
        "--work-item",
        "42",
        "--limit",
        "100",
        "--json",
    ])
    .expect("boss runs list parses");
    assert!(cli.global.json);
    let Commands::Runs {
        command: RunsCommand::List(args),
    } = cli.command
    else {
        panic!("expected RunsCommand::List");
    };
    assert_eq!(args.since.as_deref(), Some("14d"));
    assert_eq!(args.until.as_deref(), Some("1d"));
    assert_eq!(args.driver.as_deref(), Some("agy"));
    assert_eq!(args.kind.as_deref(), Some("task_implementation"));
    assert_eq!(args.status.as_deref(), Some("failed"));
    assert_eq!(args.work_item.as_deref(), Some("42"));
    assert_eq!(args.limit, Some(100));

    let mut root_cmd = Cli::command();
    let root_help = root_cmd.render_help().to_string();
    assert!(
        root_help.contains("runs"),
        "boss --help should mention runs: {root_help}"
    );

    let cost_cmd = root_cmd.find_subcommand_mut("cost").expect("cost subcommand");
    let top_cmd = cost_cmd.find_subcommand_mut("top").expect("cost top subcommand");
    let top_help = top_cmd.render_help().to_string();
    assert!(
        top_help.contains("boss runs list"),
        "boss cost top --help should cross-reference boss runs list: {top_help}"
    );
}
