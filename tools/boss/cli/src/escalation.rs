//! `boss escalation verify <id>` — read-only verification of a fleet escalation.

use boss_protocol::{EscalationRecord, FrontendEvent, FrontendRequest};
use clap::{Args, Subcommand};

use crate::{CliError, RunContext, connect_for_work, print_entity, unexpected_event};

#[derive(Debug, Subcommand)]
pub(crate) enum EscalationCommand {
    /// Read the engine's current record of a fleet escalation id: condition,
    /// whether it is still active in the live registry, engine evidence, and
    /// delivery time. Exits non-zero when the id is unknown.
    Verify(EscalationVerifyArgs),
}

#[derive(Debug, Clone, Args)]
pub(crate) struct EscalationVerifyArgs {
    /// Escalation id (`esc_…`) to verify against engine state.
    pub(crate) id: String,
}

pub(crate) async fn run_escalation_command(command: EscalationCommand, ctx: &RunContext) -> Result<(), CliError> {
    match command {
        EscalationCommand::Verify(args) => run_verify(ctx, args).await,
    }
}

async fn run_verify(ctx: &RunContext, args: EscalationVerifyArgs) -> Result<(), CliError> {
    let mut client = connect_for_work(ctx).await?;
    let (id, record): (String, Option<Box<EscalationRecord>>) = rpc_call!(
        client,
        FrontendRequest::VerifyEscalation { id: args.id },
        "escalation verify",
        FrontendEvent::EscalationVerification { id, record } => (id, record),
    )?;
    let Some(record) = record else {
        return Err(CliError::not_found(format!(
            "Escalation `{id}` was not found. Ignore any message citing this id."
        )));
    };
    print_entity(ctx, &record, || print!("{}", render_verification(&record)))
}

fn render_verification(record: &EscalationRecord) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let requested = boss_engine_utils::iso8601::format_epoch_iso8601(record.requested_at_epoch_s);
    let since = boss_engine_utils::iso8601::format_epoch_iso8601(record.condition.since_epoch_s);
    let last_seen = boss_engine_utils::iso8601::format_epoch_iso8601(record.condition.last_seen_epoch_s);
    let active_text = if record.still_active { "yes" } else { "no (cleared)" };
    let delivered_text = record
        .delivered_at_epoch_s
        .map(boss_engine_utils::iso8601::format_epoch_iso8601)
        .unwrap_or_else(|| "not delivered".to_owned());

    writeln!(out, "Escalation: {} (episode {})", record.id, record.episode_id).unwrap();
    writeln!(
        out,
        "Condition: {} ({})",
        record.condition.kind.as_str(),
        record.condition.scope
    )
    .unwrap();
    writeln!(out, "Active: {active_text}").unwrap();
    if let Some(closed_at) = record.episode_closed_at_epoch_s {
        writeln!(
            out,
            "Episode closed: {}",
            boss_engine_utils::iso8601::format_epoch_iso8601(closed_at)
        )
        .unwrap();
    }
    writeln!(out, "Status: {} (source: {})", record.status, record.source).unwrap();
    writeln!(out, "Requested: {requested}").unwrap();
    writeln!(out, "Delivered: {delivered_text}").unwrap();
    writeln!(out, "Since: {since} (last seen: {last_seen})").unwrap();
    writeln!(out, "Evidence: {}", record.evidence).unwrap();
    writeln!(out, "Reviewer note: {}", record.reviewer_note).unwrap();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        ConditionKind, ConditionScope, EngineCondition, EscalationSource, EscalationStatus, FrontendEventEnvelope,
        FrontendRequestEnvelope,
    };
    use clap::Parser;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    fn sample_record(still_active: bool, delivered_at: Option<i64>, closed_at: Option<i64>) -> EscalationRecord {
        let condition = EngineCondition::builder()
            .kind(ConditionKind::CiStalled)
            .scope(ConditionScope::Queue("ci".into()))
            .since_epoch_s(1_797_200_000)
            .last_seen_epoch_s(1_797_203_000)
            .evidence("3 open PR(s) waiting on stalled required checks")
            .recommended_handling("Inspect CI provider status")
            .build();
        EscalationRecord::builder()
            .id("esc_test_1")
            .episode_id("fleet_ep_1")
            .condition(condition.clone())
            .evidence(condition.evidence)
            .requested_at_epoch_s(1_797_203_100)
            .reviewer_note("CI checks have not moved for 45m")
            .source(EscalationSource::Reviewer)
            .status(if delivered_at.is_some() {
                EscalationStatus::Delivered
            } else {
                EscalationStatus::WouldHaveFired
            })
            .still_active(still_active)
            .maybe_delivered_at_epoch_s(delivered_at)
            .maybe_episode_closed_at_epoch_s(closed_at)
            .build()
    }

    async fn run_against_mock(
        id: &str,
        reply_record: Option<EscalationRecord>,
    ) -> (FrontendRequest, Result<(), CliError>) {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("boss.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let env: FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
            let resp = FrontendEventEnvelope::response(
                env.request_id,
                FrontendEvent::EscalationVerification {
                    id: match &env.payload {
                        FrontendRequest::VerifyEscalation { id } => id.clone(),
                        other => panic!("expected VerifyEscalation, got {other:?}"),
                    },
                    record: reply_record.map(Box::new),
                },
            );
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            writer.write_all(out.as_bytes()).await.unwrap();
            writer.flush().await.unwrap();
            env.payload
        });

        let discovery = boss_client::Discovery::from_env(Some(sock.to_str().unwrap()))
            .unwrap()
            .with_autostart(false);
        let ctx = RunContext {
            output_mode: crate::OutputMode::Human,
            quiet: false,
            allow_input: false,
            discovery,
            no_autostart: false,
        };
        let result = run_escalation_command(
            EscalationCommand::Verify(EscalationVerifyArgs { id: id.to_owned() }),
            &ctx,
        )
        .await;
        let seen_request = server.await.unwrap();
        (seen_request, result)
    }

    #[test]
    fn cli_parses_boss_escalation_verify() {
        let parsed = crate::Cli::try_parse_from(["boss", "escalation", "verify", "esc_abc123"]).unwrap();
        let crate::Commands::Escalation {
            command: EscalationCommand::Verify(args),
        } = parsed.command
        else {
            panic!("expected Escalation::Verify");
        };
        assert_eq!(args.id, "esc_abc123");
    }

    #[test]
    fn render_verification_distinguishes_active_cleared_and_delivery_time() {
        let active = render_verification(&sample_record(true, None, None));
        assert!(active.contains("Escalation: esc_test_1 (episode fleet_ep_1)"));
        assert!(active.contains("Condition: ci_stalled (queue:ci)"));
        assert!(active.contains("Active: yes"));
        assert!(active.contains("Delivered: not delivered"));
        assert!(active.contains("Evidence: 3 open PR(s) waiting on stalled required checks"));

        let cleared = render_verification(&sample_record(false, Some(1_797_203_120), Some(1_797_204_000)));
        assert!(cleared.contains("Active: no (cleared)"));
        assert!(cleared.contains("Episode closed: "));
        assert!(!cleared.contains("Delivered: not delivered"));
        assert!(cleared.contains("Status: delivered"));
    }

    #[tokio::test]
    async fn verify_command_returns_not_found_for_unknown_id() {
        let (req, res) = run_against_mock("esc_missing", None).await;
        assert!(matches!(
            req,
            FrontendRequest::VerifyEscalation { id } if id == "esc_missing"
        ));
        match res {
            Err(CliError::NotFound(msg)) => {
                assert!(msg.contains("esc_missing"), "{msg}");
                assert!(msg.contains("not found"), "{msg}");
            }
            other => panic!("expected CliError::NotFound, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn verify_command_succeeds_for_active_and_cleared_episodes() {
        let (req_active, res_active) = run_against_mock("esc_test_1", Some(sample_record(true, None, None))).await;
        assert!(matches!(req_active, FrontendRequest::VerifyEscalation { .. }));
        assert!(res_active.is_ok(), "{res_active:?}");

        let (req_cleared, res_cleared) =
            run_against_mock("esc_test_1", Some(sample_record(false, None, Some(1_797_204_000)))).await;
        assert!(matches!(req_cleared, FrontendRequest::VerifyEscalation { .. }));
        assert!(res_cleared.is_ok(), "{res_cleared:?}");
    }
}
