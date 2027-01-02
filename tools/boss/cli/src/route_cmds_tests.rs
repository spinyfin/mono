use super::*;
use boss_protocol::{RouteDecision, RouteDriverState, RouteHold, RouteSingleDriverClass, RouterStateReport};
use clap::Parser;
use serde_json::json;

fn args(flags: &[&str]) -> DecisionsArgs {
    let mut argv = vec!["boss", "route", "decisions"];
    argv.extend_from_slice(flags);
    let cli = Cli::try_parse_from(argv).unwrap();
    let Commands::Route {
        command: RouteCommand::Decisions(args),
    } = cli.command
    else {
        panic!("wrong command")
    };
    *args
}

fn row(id: i64, driver: Option<&str>) -> RouteDecision {
    RouteDecision::builder()
        .id(id)
        .execution_id("exec_example")
        .decided_at(100)
        .mode("shadow")
        .policy_digest("policy-v1")
        .work_class("revision_ci")
        .band("standard")
        .tier("standard")
        .maybe_chosen_driver(driver)
        .chosen_model("model-example")
        .chosen_effort("high")
        .basis("weighted")
        .build()
}

#[test]
fn route_parses_filters_and_shared_time_formats() {
    let parsed = args(&[
        "--driver",
        "codex",
        "--class",
        "revision_ci",
        "--band",
        "standard",
        "--basis",
        "weighted",
        "--mode",
        "shadow",
        "--trial-key",
        "trial-example",
        "--launch-outcome",
        "started",
        "--since",
        "24h",
        "--until",
        "1970-01-03T00:00:00Z",
        "--limit",
        "50",
        "--group-by",
        "class,driver,basis,mode",
        "--json",
    ]);
    let filter = parsed.filter(172800).unwrap();
    assert_eq!(filter.since_epoch_s, Some(86400));
    assert_eq!(filter.until_epoch_s, Some(172800));
    assert_eq!(filter.driver.as_deref(), Some("codex"));
    assert_eq!(filter.work_class.as_deref(), Some("revision_ci"));
    assert_eq!(filter.band.as_deref(), Some("standard"));
    assert_eq!(filter.basis.as_deref(), Some("weighted"));
    assert_eq!(filter.mode.as_deref(), Some("shadow"));
    assert_eq!(filter.trial_key.as_deref(), Some("trial-example"));
    assert_eq!(filter.launch_outcome.as_deref(), Some("started"));
    assert_eq!(filter.limit, Some(50));
    assert_eq!(args(&[]).filter(0).unwrap().limit, Some(200));
    assert_eq!(args(&["--group-by", "class"]).filter(0).unwrap().limit, Some(10000));
}

#[test]
fn route_rejects_invalid_ranges_and_options() {
    assert!(args(&["--since", "nonsense"]).filter(100).is_err());
    assert!(args(&["--since", "1h", "--until", "2h"]).filter(10000).is_err());
    for flags in [["--limit", "0"], ["--limit", "10001"], ["--group-by", "unknown"]] {
        assert!(Cli::try_parse_from(["boss", "route", "decisions", flags[0], flags[1]]).is_err());
    }
    for command in [
        vec!["boss", "route", "explain", "exec_example", "--json"],
        vec!["boss", "route", "state", "--json"],
    ] {
        assert!(Cli::try_parse_from(command).unwrap().global.json);
    }
    assert!(Cli::try_parse_from(["boss", "route", "explain"]).is_err());
}

#[test]
fn route_grouping_preserves_missing_driver_and_warns_at_limit() {
    let report = route_format::decisions(
        vec![row(1, Some("codex")), row(2, None), row(3, Some("codex"))],
        &[GroupBy::Class, GroupBy::Driver],
        3,
    );
    let text = route_format::decisions_text(&report);
    assert!(text.contains("class=revision_ci, driver=codex: 2"));
    assert!(text.contains("driver=(unset): 1"));
    assert!(text.contains("Limit reached"));
    let value = serde_json::to_value(report).unwrap();
    assert_eq!(value["returned"], 3);
    assert_eq!(value["possibly_truncated"], true);
    assert_eq!(value["groups"][0]["keys"]["driver"], json!(null));
    assert_eq!(value["groups"][1]["count"], 2);
    assert_eq!(value["group_by"], json!(["class", "driver"]));
}

#[test]
fn route_list_and_empty_results_have_text_and_json() {
    let report = route_format::decisions(vec![row(1, Some("codex"))], &[], 200);
    assert!(route_format::decisions_text(&report).contains("exec_example at 100"));
    let value = serde_json::to_value(report).unwrap();
    assert_eq!(value["decisions"][0]["chosen_driver"], "codex");
    assert_eq!(value["possibly_truncated"], false);
    let empty = route_format::decisions(vec![], &[GroupBy::Mode], 200);
    assert!(route_format::decisions_text(&empty).contains("No routing decisions matched"));
    assert_eq!(serde_json::to_value(empty).unwrap()["groups"], json!([]));
}

#[test]
fn route_explains_saved_inputs_and_each_candidate_without_claiming_a_launch() {
    let mut decision = row(1, Some("codex"));
    decision.snapshot_json = Some(
        json!({"decision": {
        "signals": {"effort_level": "large", "family_ci_fix_loops": 2},
        "pins": [], "overlays": [], "pick": {"group": 0, "point": 123},
        "candidates": [
            {"driver": "codex", "model": "model-example", "effort": "high", "verdict": "chosen", "weight": 100},
            {"driver": "claude", "verdict": "rejected", "rejection": "held", "reason": "provider cooldown until reset"},
            {"driver": "kiro", "verdict": "admissible"}
        ]}, "legacy": {"driver": "claude", "reason": "default"}})
        .to_string(),
    );
    let report = route_format::explain("exec_example", vec![decision]);
    let text = route_format::explain_text(&report);
    for expected in [
        "effort level: large",
        "family ci fix loops: 2",
        "Candidate codex",
        "weighted selection picked",
        "Candidate claude",
        "provider cooldown until reset",
        "Candidate kiro",
        "eligible, but not selected",
        "did not control the launch",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    let value = serde_json::to_value(report).unwrap();
    assert_eq!(value["execution_id"], "exec_example");
    assert_eq!(
        value["decisions"][0]["snapshot"]["decision"]["signals"]["family_ci_fix_loops"],
        2
    );
    assert_eq!(value["decisions"][0]["snapshot_status"], "available");
}

#[test]
fn route_explains_waits_and_unavailable_snapshots() {
    let mut waiting = row(1, None);
    waiting.basis = "wait".into();
    waiting.wait_reason = Some("All drivers held".into());
    waiting.next_eligible_at = Some(500);
    let mut malformed = row(2, None);
    malformed.snapshot_json = Some("broken JSON".into());
    let mut unknown = row(3, None);
    unknown.snapshot_json = Some("{}".into());
    let report = route_format::explain("exec_example", vec![waiting, malformed, unknown]);
    let text = route_format::explain_text(&report);
    assert!(text.contains("All drivers held; next eligible epoch: 500"));
    assert!(text.contains("snapshots are cleared after 30 days"));
    assert!(text.contains("invalid or unrecognized"));
    let value = serde_json::to_value(report).unwrap();
    assert_eq!(value["decisions"][0]["snapshot_status"], "unavailable");
    assert_eq!(value["decisions"][1]["snapshot_status"], "invalid");
    assert_eq!(value["decisions"][2]["snapshot_status"], "invalid");
    let empty = route_format::explain("exec_empty", vec![]);
    assert!(route_format::explain_text(&empty).contains("No routing decisions recorded"));
    assert_eq!(serde_json::to_value(empty).unwrap()["decisions"], json!([]));
}

#[test]
fn route_state_shows_capacity_holds_and_single_driver_classes() {
    let report = RouterStateReport {
        generated_at_epoch_s: 100,
        policy_digest: "policy-v1".into(),
        drivers: vec![
            RouteDriverState::builder()
                .driver("codex")
                .enabled(true)
                .health("held")
                .holds(vec![RouteHold {
                    reason: "cooldown".into(),
                    next_eligible_at: Some(500),
                }])
                .running_workers(2)
                .band("held")
                .allowances(vec![])
                .build(),
        ],
        single_driver_classes: vec![RouteSingleDriverClass {
            work_class: "review".into(),
            driver: "codex".into(),
        }],
    };
    let text = route_format::state_text(&report);
    for expected in [
        "no provider probes",
        "Driver codex",
        "running workers: 2",
        "cooldown",
        "next eligible at: 500",
        "review: codex",
        "sustainable workers milli: not recorded",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    let value = serde_json::to_value(&report).unwrap();
    assert_eq!(value["drivers"][0]["running_workers"], 2);
    assert_eq!(value["drivers"][0]["sustainable_workers_milli"], json!(null));
    let empty = RouterStateReport {
        drivers: vec![],
        single_driver_classes: vec![],
        ..report
    };
    assert!(route_format::state_text(&empty).contains("No drivers recorded"));
}
