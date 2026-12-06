//! Inspect and resolve the engine's background question evaluations.
use crate::{CliError, RunContext, connect_for_work, print_entity, unexpected_event};
use boss_protocol::{
    FrontendEvent, FrontendRequest, GatekeeperDigest, GatekeeperDisposition, GatekeeperEvent, GatekeeperEventState,
    GatekeeperResolution, OperatorAnswer, OperatorAnswerType, OperatorQuestion,
};
use clap::{Args, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum DigestFilter {
    All,
    Answered,
    PushedBack,
    Forwarded,
    Withdrawn,
    Bypassed,
}

impl DigestFilter {
    pub(crate) fn matches(self, event: &GatekeeperEvent) -> bool {
        let is_passthrough = event.state == GatekeeperEventState::Passthrough
            || event.disposition.is_some_and(GatekeeperDisposition::is_passthrough);
        match self {
            Self::All => true,
            Self::Answered => matches!(
                event.disposition,
                Some(GatekeeperDisposition::Answered | GatekeeperDisposition::ReBriefed)
            ),
            Self::PushedBack => event.disposition == Some(GatekeeperDisposition::PushedBack),
            Self::Forwarded => matches!(
                event.disposition,
                Some(GatekeeperDisposition::Forwarded | GatekeeperDisposition::RaisedCard)
            ),
            Self::Withdrawn => event.disposition == Some(GatekeeperDisposition::QuestionWithdrawn),
            Self::Bypassed => is_passthrough,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum GatekeeperCommand {
    Resolve(ResolveArgs),
    Digest {
        #[arg(long = "product-id")]
        product: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long, value_enum, default_value_t = DigestFilter::All)]
        filter: DigestFilter,
    },
    Show {
        event: String,
    },
    Notes {
        #[command(subcommand)]
        command: NotesCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum NotesCommand {
    Show,
    Write {
        file: std::path::PathBuf,
        #[arg(long)]
        gatekeeper_event: String,
        #[arg(long)]
        spawn_token: String,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Outcome {
    Answer,
    PushBack,
    ReBrief,
    Forward,
    RaiseCard,
}

#[derive(Debug, Args)]
pub(crate) struct ResolveArgs {
    event: String,
    #[arg(long)]
    outcome: Outcome,
    #[arg(long)]
    summary: String,
    /// Yes/no, or an existing multiple-choice option label verbatim.
    #[arg(long)]
    answer: Option<String>,
    #[arg(long)]
    feedback: Option<String>,
    #[arg(long)]
    brief_file: Option<std::path::PathBuf>,
    #[arg(long)]
    question: Option<String>,
    #[arg(long)]
    explanation_file: Option<std::path::PathBuf>,
    #[arg(long = "on-item", value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    work_item: Option<String>,
    #[arg(long)]
    complete_on_yes: bool,
    /// A JSON OperatorAnswerType for a new card; defaults to yes/no.
    /// Forwarded cards always retain their stored answer type and bindings.
    #[arg(long)]
    answer_type_file: Option<std::path::PathBuf>,
}

fn read_file(path: &std::path::Path) -> Result<String, CliError> {
    std::fs::read_to_string(path).map_err(|error| CliError::usage(format!("Cannot read {}: {error}", path.display())))
}

fn required<T>(value: Option<T>, flag: &str) -> Result<T, CliError> {
    value.ok_or_else(|| CliError::usage(format!("This outcome requires --{flag}.")))
}

impl ResolveArgs {
    fn request(self) -> Result<FrontendRequest, CliError> {
        let resolution = match self.outcome {
            Outcome::Answer => {
                let answer = self.answer.map(|value| match value.as_str() {
                    "yes" => OperatorAnswer::YesNo { value: true },
                    "no" => OperatorAnswer::YesNo { value: false },
                    _ => OperatorAnswer::MultipleChoice { value },
                });
                GatekeeperResolution::Answer { answer }
            }
            Outcome::PushBack => GatekeeperResolution::PushBack {
                feedback: required(self.feedback, "feedback")?,
            },
            Outcome::ReBrief => GatekeeperResolution::ReBrief {
                description: read_file(&required(self.brief_file, "brief-file")?)?,
            },
            Outcome::Forward | Outcome::RaiseCard => {
                let text = required(self.question, "question")?;
                let explanation = read_file(&required(self.explanation_file, "explanation-file")?)?;
                if matches!(self.outcome, Outcome::Forward) {
                    if self.answer_type_file.is_some() || self.complete_on_yes || self.work_item.is_some() {
                        return Err(CliError::usage(
                            "Forward rewrites only the question and explanation; existing answer bindings are immutable.",
                        ));
                    }
                    GatekeeperResolution::Forward { text, explanation }
                } else {
                    let answer_type = self
                        .answer_type_file
                        .map(|path| {
                            serde_json::from_str::<OperatorAnswerType>(&read_file(&path)?)
                                .map_err(|error| CliError::usage(format!("Invalid answer type: {error}")))
                        })
                        .transpose()?
                        .unwrap_or(OperatorAnswerType::YesNo);
                    let question = OperatorQuestion {
                        text,
                        explanation,
                        answer_type,
                    };
                    boss_protocol::validate_gatekeeper_card(&question).map_err(CliError::usage)?;
                    GatekeeperResolution::RaiseCard {
                        on_item: required(self.work_item, "on-item")?,
                        question: Box::new(question),
                        complete_item_on_yes: self.complete_on_yes,
                    }
                }
            }
        };
        Ok(FrontendRequest::ResolveGatekeeperEvent {
            event_id: self.event,
            decision_summary: self.summary,
            resolution,
        })
    }
}

pub(crate) fn format_gatekeeper_digest(digest: &GatekeeperDigest) -> String {
    let total = digest.events.len();
    let mut answered = 0usize;
    let mut pushed_back = 0usize;
    let mut forwarded = 0usize;
    let mut withdrawn = 0usize;
    let mut bypassed = 0usize;
    let mut evaluating = 0usize;
    let mut superseded = 0usize;

    for detail in &digest.events {
        let event = &detail.event;
        if event.state == GatekeeperEventState::Passthrough
            || event.disposition.is_some_and(GatekeeperDisposition::is_passthrough)
        {
            bypassed += 1;
        } else if let Some(disposition) = event.disposition {
            match disposition {
                GatekeeperDisposition::Answered | GatekeeperDisposition::ReBriefed => answered += 1,
                GatekeeperDisposition::PushedBack => pushed_back += 1,
                GatekeeperDisposition::Forwarded | GatekeeperDisposition::RaisedCard => forwarded += 1,
                GatekeeperDisposition::QuestionWithdrawn => withdrawn += 1,
                GatekeeperDisposition::SupersededByOperator | GatekeeperDisposition::SupersededByNewerEvent => {
                    superseded += 1;
                }
                GatekeeperDisposition::PassthroughUnavailable
                | GatekeeperDisposition::PassthroughTimeout
                | GatekeeperDisposition::PassthroughLoopCap
                | GatekeeperDisposition::PassthroughRateLimit => bypassed += 1,
            }
        } else if event.state.is_active() {
            evaluating += 1;
        }
    }

    let noun = if total == 1 { "question" } else { "questions" };
    let mut parts = Vec::new();
    if answered > 0 {
        parts.push(format!("{answered} answered"));
    }
    if pushed_back > 0 {
        parts.push(format!("{pushed_back} pushed back"));
    }
    if forwarded > 0 {
        parts.push(format!("{forwarded} forwarded"));
    }
    if withdrawn > 0 {
        parts.push(format!("{withdrawn} withdrawn"));
    }
    if bypassed > 0 {
        parts.push(format!("{bypassed} bypassed"));
    }
    if evaluating > 0 {
        parts.push(format!("{evaluating} evaluating"));
    }
    if superseded > 0 {
        parts.push(format!("{superseded} superseded"));
    }

    let mut lines = Vec::new();
    if parts.is_empty() {
        lines.push(format!("Gatekeeper Digest: {total} {noun}"));
    } else {
        lines.push(format!("Gatekeeper Digest ({total} {noun}): {}", parts.join(", ")));
    }
    if bypassed > 0 {
        let bypassed_noun = if bypassed == 1 {
            "question bypassed"
        } else {
            "questions bypassed"
        };
        lines.push(format!(
            "Degraded passthrough: {bypassed} {bypassed_noun} the coordinator and went directly to you."
        ));
    }
    for detail in &digest.events {
        let event = &detail.event;
        let outcome = event.display_outcome();
        let mut line = format!(
            "  {} on {} [{}] ({}, ts={})",
            event.id,
            event.work_item_id,
            outcome,
            event.trigger_kind,
            event.activity_timestamp()
        );
        if event.disposition != Some(GatekeeperDisposition::QuestionWithdrawn)
            && let Some(summary) = event
                .decision_summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            line.push_str(&format!(" — {summary}"));
        }
        lines.push(line);
        for action in &detail.actions {
            let mut action_line = format!("    - {} on {}", action.action_kind, action.target_id);
            if let Some(note) = action.detail_summary() {
                action_line.push_str(&format!(" — {note}"));
            }
            lines.push(action_line);
        }
    }
    let notes = digest.notes.trim();
    if !notes.is_empty() {
        lines.push(String::new());
        lines.push("Background coordinator notes:".to_owned());
        for note_line in boss_engine_utils::notes_fence::render_bg_coordinator_notes_fence(notes).lines() {
            lines.push(format!("  {note_line}"));
        }
    }
    lines.join("\n")
}

pub(crate) async fn run(command: GatekeeperCommand, ctx: &RunContext) -> Result<(), CliError> {
    let notes_only = matches!(
        command,
        GatekeeperCommand::Notes {
            command: NotesCommand::Show
        }
    );
    let digest_filter = match &command {
        GatekeeperCommand::Digest { filter, .. } => Some(*filter),
        _ => None,
    };
    let request = match command {
        GatekeeperCommand::Resolve(args) => args.request()?,
        GatekeeperCommand::Digest { product, limit, .. } => FrontendRequest::GetGatekeeperDigest {
            product_id: product,
            work_item_id: None,
            limit: Some(limit),
        },
        GatekeeperCommand::Show { event } => FrontendRequest::GetGatekeeperEvent { event_id: event },
        GatekeeperCommand::Notes {
            command: NotesCommand::Show,
        } => FrontendRequest::GetGatekeeperDigest {
            product_id: None,
            work_item_id: None,
            limit: Some(1),
        },
        GatekeeperCommand::Notes {
            command:
                NotesCommand::Write {
                    file,
                    gatekeeper_event,
                    spawn_token,
                },
        } => FrontendRequest::WriteGatekeeperNotes {
            event_id: gatekeeper_event,
            spawn_token,
            body: read_file(&file)?,
        },
    };
    let mut client = connect_for_work(ctx).await?;
    match client.send_request(&request).await.map_err(CliError::internal)? {
        FrontendEvent::GatekeeperEvent { detail } => {
            let value = serde_json::to_value(&detail).map_err(CliError::internal)?;
            print_entity(ctx, &value, || {
                println!("{}", serde_json::to_string_pretty(&value).expect("JSON value"))
            })
        }
        FrontendEvent::GatekeeperDigest { mut digest } => {
            if notes_only {
                let value = serde_json::json!({"notes": digest.notes});
                print_entity(ctx, &value, || {
                    println!("{}", serde_json::to_string_pretty(&value).expect("JSON value"))
                })
            } else {
                if let Some(filter) = digest_filter
                    && filter != DigestFilter::All
                {
                    digest.events.retain(|detail| filter.matches(&detail.event));
                }
                let value = serde_json::to_value(&digest).map_err(CliError::internal)?;
                print_entity(ctx, &value, || println!("{}", format_gatekeeper_digest(&digest)))
            }
        }
        FrontendEvent::GatekeeperNotesWritten => {
            let value = serde_json::json!({"written": true});
            print_entity(ctx, &value, || {
                println!("{}", serde_json::to_string_pretty(&value).expect("JSON value"))
            })
        }
        FrontendEvent::GatekeeperRejected { message, .. } => Err(CliError::usage(message)),
        FrontendEvent::GatekeeperSupersededByOperator { .. } => Err(CliError::usage(
            "A human or interactive coordinator edit superseded this event.",
        )),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(CliError::application(message))
        }
        FrontendEvent::WorkerTierDenied { denial } => Err(CliError::application(denial.message)),
        other => Err(unexpected_event("gatekeeper", &other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(arguments: &[&str]) -> GatekeeperCommand {
        let cli = crate::commands::Cli::try_parse_from(arguments).unwrap();
        let crate::commands::Commands::Gatekeeper { command } = cli.command else {
            panic!("gatekeeper command")
        };
        command
    }

    #[test]
    fn resolution_and_read_verbs_parse_their_public_arguments() {
        let GatekeeperCommand::Resolve(args) = parse(&[
            "boss",
            "gatekeeper",
            "resolve",
            "gk_event",
            "--outcome",
            "answer",
            "--summary",
            "Linked prerequisite",
        ]) else {
            panic!("resolve")
        };
        assert!(matches!(
            args.request().unwrap(),
            FrontendRequest::ResolveGatekeeperEvent {
                resolution: GatekeeperResolution::Answer { answer: None },
                ..
            }
        ));
        let GatekeeperCommand::Resolve(args) = parse(&[
            "boss",
            "gatekeeper",
            "resolve",
            "gk_event",
            "--outcome",
            "answer",
            "--summary",
            "Evidence supplied",
            "--answer",
            "yes",
        ]) else {
            panic!("resolve")
        };
        assert!(matches!(
            args.request().unwrap(),
            FrontendRequest::ResolveGatekeeperEvent {
                resolution: GatekeeperResolution::Answer {
                    answer: Some(OperatorAnswer::YesNo { value: true })
                },
                ..
            }
        ));
        assert!(matches!(
            parse(&[
                "boss",
                "gatekeeper",
                "digest",
                "--product-id",
                "prod_example",
                "--limit",
                "5"
            ]),
            GatekeeperCommand::Digest { limit: 5, .. }
        ));
        assert!(matches!(
            parse(&["boss", "gatekeeper", "show", "gk_event"]),
            GatekeeperCommand::Show { .. }
        ));
        assert!(matches!(
            parse(&["boss", "gatekeeper", "notes", "show"]),
            GatekeeperCommand::Notes {
                command: NotesCommand::Show
            }
        ));
        let GatekeeperCommand::Notes {
            command:
                NotesCommand::Write {
                    file,
                    gatekeeper_event,
                    spawn_token,
                },
        } = parse(&[
            "boss",
            "gatekeeper",
            "notes",
            "write",
            "/tmp/bg-coordinator/scratch/notes.md",
            "--gatekeeper-event",
            "gk_event",
            "--spawn-token",
            "gen-secret",
        ])
        else {
            panic!("notes write")
        };
        assert_eq!(file, std::path::PathBuf::from("/tmp/bg-coordinator/scratch/notes.md"));
        assert_eq!(gatekeeper_event, "gk_event");
        assert_eq!(spawn_token, "gen-secret");
    }

    #[test]
    fn file_input_and_forward_binding_restrictions_are_checked_before_rpc() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "Replacement brief").unwrap();
        let GatekeeperCommand::Resolve(args) = parse(&[
            "boss",
            "gatekeeper",
            "resolve",
            "gk_event",
            "--outcome",
            "re-brief",
            "--summary",
            "Evidence supplied",
            "--brief-file",
            file.path().to_str().unwrap(),
        ]) else {
            panic!("resolve")
        };
        assert!(
            matches!(args.request().unwrap(), FrontendRequest::ResolveGatekeeperEvent { resolution: GatekeeperResolution::ReBrief { description }, .. } if description == "Replacement brief")
        );
        let GatekeeperCommand::Resolve(args) = parse(&[
            "boss",
            "gatekeeper",
            "resolve",
            "gk_event",
            "--outcome",
            "forward",
            "--summary",
            "Human decision",
            "--question",
            "Continue?",
            "--explanation-file",
            file.path().to_str().unwrap(),
            "--complete-on-yes",
        ]) else {
            panic!("resolve")
        };
        assert!(
            args.request()
                .unwrap_err()
                .to_string()
                .contains("bindings are immutable")
        );
    }

    #[test]
    fn digest_formatting_and_filters_distinguish_withdrawn_from_degraded_passthrough() {
        use boss_protocol::{GatekeeperEventDetail, GatekeeperTriggerKind};

        let withdrawn = GatekeeperEventDetail {
            event: GatekeeperEvent::builder()
                .id("gk_wd")
                .work_item_id("task_dep")
                .product_id("prod_1")
                .execution_id("exec_1")
                .created_at("100")
                .original_payload_json(
                    r#"{"question":{"answer_type":{"kind":"link_prerequisite_task","work_item_id":"task_p","name":"Prereq"}}}"#,
                )
                .state(GatekeeperEventState::Resolved)
                .disposition(GatekeeperDisposition::QuestionWithdrawn)
                .decision_summary("question withdrawn: task_not_parkable")
                .resolved_at("105")
                .task_description_sha256("sha")
                .task_snapshot_updated_at("100")
                .trigger_kind(GatekeeperTriggerKind::OperatorQuestion)
                .build(),
            actions: vec![],
        };
        let answered = GatekeeperEventDetail {
            event: GatekeeperEvent::builder()
                .id("gk_ans")
                .work_item_id("task_ok")
                .product_id("prod_1")
                .execution_id("exec_2")
                .created_at("90")
                .original_payload_json("{}")
                .state(GatekeeperEventState::Resolved)
                .disposition(GatekeeperDisposition::Answered)
                .decision_summary("Answered directly")
                .resolved_at("95")
                .task_description_sha256("sha")
                .task_snapshot_updated_at("90")
                .trigger_kind(GatekeeperTriggerKind::OperatorQuestion)
                .build(),
            actions: vec![],
        };

        let digest = GatekeeperDigest {
            events: vec![withdrawn.clone(), answered.clone()],
            notes: String::new(),
        };
        let rendered = format_gatekeeper_digest(&digest);
        assert!(
            rendered.contains("Gatekeeper Digest (2 questions): 1 answered, 1 withdrawn"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Withdrawn: the task already waits on that prerequisite"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("Degraded passthrough"),
            "withdrawn questions must not trigger degraded passthrough banner: {rendered}"
        );
        assert!(!rendered.contains("bypassed"), "{rendered}");

        assert!(DigestFilter::Withdrawn.matches(&withdrawn.event));
        assert!(!DigestFilter::Bypassed.matches(&withdrawn.event));
        assert!(DigestFilter::All.matches(&withdrawn.event));

        let GatekeeperCommand::Digest { filter, .. } =
            parse(&["boss", "gatekeeper", "digest", "--filter", "withdrawn"])
        else {
            panic!("digest")
        };
        assert_eq!(filter, DigestFilter::Withdrawn);
    }
}
