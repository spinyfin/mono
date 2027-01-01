//! `boss activity` — the engine's cross-item Activity feed.

use crate::*;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum ActivityImportanceArg {
    Key,
    Normal,
}

impl From<ActivityImportanceArg> for boss_protocol::ActivityImportance {
    fn from(value: ActivityImportanceArg) -> Self {
        match value {
            ActivityImportanceArg::Key => Self::Key,
            ActivityImportanceArg::Normal => Self::Normal,
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct ActivityArgs {
    /// Product id, slug, or name. Defaults to every product.
    #[arg(long)]
    product: Option<String>,
    /// Event kind to include (for example work_item_started, pr_opened).
    /// Repeat or comma-separate for several.
    #[arg(long, value_delimiter = ',')]
    kind: Vec<String>,
    /// Show only `key` or `normal` events.
    #[arg(long, value_enum)]
    importance: Option<ActivityImportanceArg>,
    /// Maximum events to print from this page.
    #[arg(long, default_value_t = 50)]
    limit: u32,
    /// Continue from a previous page's `next_cursor.seq`.
    #[arg(long)]
    cursor: Option<i64>,
}

fn parse_kind(raw: &str) -> Result<boss_protocol::WorkItemHistoryEventKind, CliError> {
    let normalized = raw.trim().to_ascii_lowercase();
    serde_json::from_value(serde_json::Value::String(normalized.clone())).map_err(|_| {
        CliError::usage(format!(
            "unknown activity kind `{raw}`; use a snake_case event kind such as `pr_opened`"
        ))
    })
}

fn format_activity_event(event: &boss_protocol::ActivityEvent) -> String {
    let when = event
        .event
        .occurred_at_epoch_s
        .map(|epoch| format_stored_epoch(&epoch.to_string()))
        .unwrap_or_else(|| "unknown time".to_owned());
    let item = event
        .event
        .links
        .iter()
        .find(|link| {
            link.kind == boss_protocol::WorkItemHistoryLinkKind::WorkItem && link.target == event.event.work_item_id
        })
        .map(|link| {
            let short = event
                .event
                .work_item_short_id
                .map(|id| format!("#{id} "))
                .unwrap_or_default();
            format!("{short}{}", link.label)
        })
        .unwrap_or_else(|| event.event.work_item_id.clone());
    let importance = match event.importance {
        boss_protocol::ActivityImportance::Key => "key",
        boss_protocol::ActivityImportance::Normal => "normal",
    };
    format!(
        "{when}  {importance:<6}  {:<16}  {}  {}",
        event.product.slug, item, event.event.title
    )
}

pub(crate) async fn run_activity_command(args: ActivityArgs, ctx: &RunContext) -> Result<(), CliError> {
    let kinds = args
        .kind
        .iter()
        .map(|kind| parse_kind(kind))
        .collect::<Result<Vec<_>, _>>()?;
    let mut client = connect_for_work(ctx).await?;
    let feed = client
        .call(rpc::GetActivityFeed {
            product: args.product,
            kinds,
            categories: Vec::new(),
            importance: args.importance.map(Into::into),
            limit: Some(args.limit),
            cursor: args.cursor.map(|seq| boss_protocol::ActivityCursor {
                epoch_id: boss_protocol::ACTIVITY_CURSOR_EPOCH.to_owned(),
                seq,
            }),
        })
        .await
        .map_err(|err| CliError::rpc("activity", err))?
        .feed;
    print_entity(ctx, &feed, || {
        if feed.events.is_empty() {
            println!("No activity.");
        } else {
            for event in &feed.events {
                println!("{}", format_activity_event(event));
            }
        }
        if let Some(cursor) = &feed.next_cursor {
            eprintln!(
                "More activity available; continue with --cursor {} (repeat the filters).",
                cursor.seq
            );
        }
    })?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_kinds_parse_from_snake_case() {
        assert_eq!(
            parse_kind("pr_opened").unwrap(),
            boss_protocol::WorkItemHistoryEventKind::PrOpened
        );
        assert!(parse_kind("not_a_kind").is_err());
    }

    #[test]
    fn activity_args_parse_from_the_top_level_command() {
        let cli = Cli::try_parse_from([
            "boss",
            "activity",
            "--product",
            "mono",
            "--kind",
            "pr_opened,work_item_failed",
            "--importance",
            "key",
            "--limit",
            "5",
        ])
        .unwrap();
        let Commands::Activity(args) = cli.command else {
            panic!("expected activity command");
        };
        assert_eq!(args.product.as_deref(), Some("mono"));
        assert_eq!(args.kind, vec!["pr_opened", "work_item_failed"]);
        assert!(matches!(args.importance, Some(ActivityImportanceArg::Key)));
        assert_eq!(args.limit, 5);
    }

    #[test]
    fn format_activity_event_uses_root_work_item_link_when_revision_link_comes_first() {
        let event = boss_protocol::ActivityEvent {
            actors: Vec::new(),
            event: boss_protocol::WorkItemHistoryEvent::builder()
                .id("audit:3")
                .work_item_id("root")
                .work_item_short_id(42)
                .kind(boss_protocol::WorkItemHistoryEventKind::ReviewCompleted)
                .title("Review completed: 3 findings, revision created")
                .links(vec![
                    boss_protocol::WorkItemHistoryLink {
                        kind: boss_protocol::WorkItemHistoryLinkKind::WorkItem,
                        label: "Revision".to_owned(),
                        target: "rev".to_owned(),
                    },
                    boss_protocol::WorkItemHistoryLink {
                        kind: boss_protocol::WorkItemHistoryLinkKind::WorkItem,
                        label: "Root item".to_owned(),
                        target: "root".to_owned(),
                    },
                ])
                .occurred_at_epoch_s(1_790_000_000)
                .build(),
            ledger_id: 3,
            importance: boss_protocol::ActivityImportance::Normal,
            product: boss_protocol::ActivityProduct {
                id: "prod".to_owned(),
                name: "Mono".to_owned(),
                slug: "mono".to_owned(),
            },
        };
        let line = format_activity_event(&event);
        assert!(line.contains("#42 Root item"), "expected root item label, got: {line}");
        assert!(!line.contains("#42 Revision"), "unexpected revision label: {line}");
    }
}
