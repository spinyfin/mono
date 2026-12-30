pub(crate) use std::collections::HashMap;
pub(crate) use std::io::{self, IsTerminal, Read, Write};
pub(crate) use std::path::PathBuf;
pub(crate) use std::process::{Command, ExitCode};

pub(crate) use anyhow::Result;
pub(crate) use boss_client::{
    BossClient, Discovery, EngineStopOutcome, discover_running_engine, ensure_engine_running, stop_engine,
};
pub(crate) use boss_protocol::AddDependencyInput;
pub(crate) use boss_protocol::AnswerAgentRun;
pub(crate) use boss_protocol::Attention;
pub(crate) use boss_protocol::AttentionGroup;
pub(crate) use boss_protocol::Automation;
pub(crate) use boss_protocol::AutomationDedupSuppression;
pub(crate) use boss_protocol::AutomationPatch;
pub(crate) use boss_protocol::AutomationRun;
pub(crate) use boss_protocol::AutomationTrigger;
pub(crate) use boss_protocol::BackgroundWorkItem;
pub(crate) use boss_protocol::BackgroundWorkKind;
pub(crate) use boss_protocol::CREATED_VIA_CLI;
pub(crate) use boss_protocol::CiBudgetSnapshot;
pub(crate) use boss_protocol::CiRemediation;
pub(crate) use boss_protocol::CommentAnchor;
pub(crate) use boss_protocol::ConflictHotspotReport;
pub(crate) use boss_protocol::ConflictResolution;
pub(crate) use boss_protocol::CostBucket;
pub(crate) use boss_protocol::CostMeasurement;
pub(crate) use boss_protocol::CreateAttentionInput;
pub(crate) use boss_protocol::CreateAutomationInput;
pub(crate) use boss_protocol::CreateChoreInput;
pub(crate) use boss_protocol::CreateCommentInput;
pub(crate) use boss_protocol::CreateDecisionInput;
pub(crate) use boss_protocol::CreateIdeaInput;
pub(crate) use boss_protocol::CreateInvestigationInput;
pub(crate) use boss_protocol::CreateManyChoresInput;
pub(crate) use boss_protocol::CreateManyTasksInput;
pub(crate) use boss_protocol::CreateProductInput;
pub(crate) use boss_protocol::CreateProjectInput;
pub(crate) use boss_protocol::CreateRevisionInput;
pub(crate) use boss_protocol::CreateTaskInput;
pub(crate) use boss_protocol::Decision;
pub(crate) use boss_protocol::DependencyDirection;
pub(crate) use boss_protocol::DependencyEdge;
pub(crate) use boss_protocol::DependencyFilter;
pub(crate) use boss_protocol::DriverQuotaOutcome;
pub(crate) use boss_protocol::DriverQuotaSnapshot;
pub(crate) use boss_protocol::DriverQuotaWindow;
pub(crate) use boss_protocol::EditorialAction;
pub(crate) use boss_protocol::EditorialRules;
pub(crate) use boss_protocol::EffortAuditReport;
pub(crate) use boss_protocol::EffortLevel;
pub(crate) use boss_protocol::EngineAttemptListEntry;
pub(crate) use boss_protocol::ExecutionKind;
pub(crate) use boss_protocol::FollowupMemberOverride;
pub(crate) use boss_protocol::FrontendEvent;
pub(crate) use boss_protocol::FrontendRequest;
pub(crate) use boss_protocol::GitHubAuthStateDto;
pub(crate) use boss_protocol::Idea;
pub(crate) use boss_protocol::IdeaPatch;
pub(crate) use boss_protocol::LinkExternalRefInput;
pub(crate) use boss_protocol::ListDependenciesInput;
pub(crate) use boss_protocol::OrgAuthState;
pub(crate) use boss_protocol::ParkWake;
pub(crate) use boss_protocol::PlannerOutput;
pub(crate) use boss_protocol::PlannerRun;
pub(crate) use boss_protocol::PrWorkItemMatch;
pub(crate) use boss_protocol::Product;
pub(crate) use boss_protocol::Project;
pub(crate) use boss_protocol::ProjectDesignDocState;
pub(crate) use boss_protocol::ReasoningMode;
pub(crate) use boss_protocol::RemoveDependencyInput;
pub(crate) use boss_protocol::ResolveProjectDesignDocOutput;
pub(crate) use boss_protocol::ResolvedDesignDocKind;
pub(crate) use boss_protocol::SetProductEditorialRulesInput;
pub(crate) use boss_protocol::SetProductExternalTrackerInput;
pub(crate) use boss_protocol::SetProjectDesignDocInput;
pub(crate) use boss_protocol::SetTaskDocPointerInput;
pub(crate) use boss_protocol::Task;
pub(crate) use boss_protocol::TaskCostReport;
pub(crate) use boss_protocol::TaskRuntime;
pub(crate) use boss_protocol::UnpopulatePreservedTask;
pub(crate) use boss_protocol::WindowCostReport;
pub(crate) use boss_protocol::WorkAttentionItem;
pub(crate) use boss_protocol::WorkComment;
pub(crate) use boss_protocol::WorkExecution;
pub(crate) use boss_protocol::WorkItem;
pub(crate) use boss_protocol::WorkItemDependencyDetail;
pub(crate) use boss_protocol::WorkItemPatch;
pub(crate) use boss_protocol::{RunsListReport, TopCostReport};
pub(crate) use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
pub(crate) use comfy_table::{Cell, ContentArrangement, Table};
pub(crate) use serde::Serialize;

mod attach;
mod buildkite_release;
mod capture;
mod ci;
mod context;
mod pr;
mod propose;
mod repo_resolution;
pub(crate) use boss_github as github_app;
pub(crate) use git_utils::repo_slug::short_name_for;
pub(crate) use selector_scope::get_work_item;

/// Send an RPC request and map the engine's reply to a `Result`.
///
/// Encapsulates the boilerplate shared by every dedicated RPC wrapper:
/// it awaits `send_request`, maps transport failures through
/// [`CliError::internal`], yields the happy-path value on the expected
/// event variant, maps `WorkError`/`Error` events to
/// [`CliError::application`], and any other event to [`unexpected_event`]
/// with the supplied context `$label`.
///
/// The common form wraps the happy-path value in `Ok`:
/// ```ignore
/// rpc_call!(
///     client,
///     FrontendRequest::GetAutomation { id: id.to_owned() },
///     "automation show",
///     FrontendEvent::AutomationResult { automation, .. } => automation,
/// )
/// ```
///
/// When the happy arm already yields a `Result` (e.g. it runs
/// `expect_product(item)`), prefix the invocation with `try` so the
/// value is returned as-is instead of being wrapped in `Ok`:
/// ```ignore
/// rpc_call!(
///     try client,
///     FrontendRequest::CreateProduct { input },
///     "product create",
///     FrontendEvent::WorkItemCreated { item } => expect_product(item),
/// )
/// ```
macro_rules! rpc_call {
    // Internal: run the request and dispatch on the reply. `$result` must
    // evaluate to the wrapper's `Result` return type.
    (@run $client:expr, $req:expr, $label:expr, $happy:pat => $result:expr) => {
        match $client.send_request(&$req).await.map_err(CliError::internal)? {
            $happy => $result,
            FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                Err(CliError::application(message))
            }
            FrontendEvent::DependencyCycleRejected { error } => Err(CliError::application(error.to_string())),
            // Worker-tier refusal. Handled in the shared macro rather than
            // per verb because any verb can draw one: the engine's gate runs
            // before dispatch and applies to the whole surface. The denial's
            // own message already names the refused verb and the `boss
            // propose …` to use instead, so it renders as-is.
            FrontendEvent::WorkerTierDenied { denial } => Err(CliError::application(denial.message)),
            other => Err(unexpected_event($label, &other)),
        }
    };
    // Happy arm already yields a `Result`; return it unchanged.
    (try $client:expr, $req:expr, $label:expr, $happy:pat => $value:expr $(,)?) => {
        rpc_call!(@run $client, $req, $label, $happy => $value)
    };
    // Happy arm yields a plain value; wrap it in `Ok`.
    ($client:expr, $req:expr, $label:expr, $happy:pat => $value:expr $(,)?) => {
        rpc_call!(@run $client, $req, $label, $happy => Ok($value))
    };
}

use boss_protocol::rpc;

mod activity_cmds;
mod automation_cmds;
mod candidate_commands;
mod commands;
mod comment_commands;
mod conflict_commands;
mod conflict_rebase;
mod coordinator;
mod cost_cmds;
mod cost_quota_cmds;
mod cost_review_yield;
mod data;
mod decision_commands;
mod dependency_filter_args;
mod engine_cmds;
mod execution_cmds;
mod gatekeeper;
mod gatekeeper_bug;
mod guidance;
mod handoff;
mod idea_args;
mod idea_commands;
mod merge_intent_history;
mod operator_question_text;
mod output;
mod project_create_args;
mod project_deps;
mod report;
mod selector_scope;
mod status_args;
mod task_list;
mod work_cmds;
mod work_update_args;

pub(crate) use automation_cmds::*;
pub(crate) use boss_client::time_fmt::*;
pub(crate) use boss_client::{execution_lines, time_fmt};
pub(crate) use commands::*;
pub(crate) use comment_commands::*;
pub(crate) use conflict_commands::*;
pub(crate) use data::*;
pub(crate) use decision_commands::*;
pub(crate) use dependency_filter_args::*;
pub(crate) use engine_cmds::*;
pub(crate) use idea_args::*;
pub(crate) use idea_commands::*;
pub(crate) use output::*;
pub(crate) use project_create_args::*;
pub(crate) use status_args::*;
pub(crate) use work_cmds::*;
pub(crate) use work_update_args::*;

#[cfg(test)]
mod create_target_repo_tests;
#[cfg(test)]
mod set_doc_parse_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod work_item_id_surface_tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Human,
    Json,
}

#[derive(bon::Builder, Debug, Serialize)]
#[builder(on(String, into))]
pub(crate) struct CliReferenceDocument {
    pub(crate) cli: &'static str,
    pub(crate) usage_rules: Vec<&'static str>,
    pub(crate) selector_semantics: Vec<&'static str>,
    pub(crate) status_semantics: Vec<&'static str>,
    pub(crate) workflow_guidance: Vec<&'static str>,
    pub(crate) commands: Vec<CliReferenceSection>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CliReferenceSection {
    pub(crate) path: String,
    pub(crate) help: String,
}

#[derive(Debug)]
pub(crate) enum CliError {
    Usage(String),
    Failed(String),
    NotFound(String),
    Conflict(String),
    EngineUnavailable(String),
    Application(String),
    /// A command with its own documented exit codes (`boss capture`).
    Exit {
        code: u8,
        message: String,
    },
    Internal(anyhow::Error),
}

impl From<boss_cli_capture::CaptureError> for CliError {
    fn from(err: boss_cli_capture::CaptureError) -> Self {
        match err {
            boss_cli_capture::CaptureError::Exit { code, message } => Self::Exit { code, message },
            boss_cli_capture::CaptureError::Internal(err) => Self::internal(err),
        }
    }
}

impl CliError {
    pub(crate) fn rpc(context: &str, error: boss_client::RpcCallError) -> Self {
        match error {
            boss_client::RpcCallError::Transport(error) => Self::internal(error),
            boss_client::RpcCallError::Reply(event) => match *event {
                FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
                    Self::application(message)
                }
                FrontendEvent::DependencyCycleRejected { error } => Self::application(error.to_string()),
                other => unexpected_event(context, &other),
            },
        }
    }

    pub(crate) fn internal(err: impl Into<anyhow::Error>) -> Self {
        let err = err.into();
        // A transport failure that survived the client's retry policy is an
        // availability problem, not an internal bug: exit 5, message intact.
        if err.downcast_ref::<boss_client::EngineUnreachable>().is_some()
            || err.downcast_ref::<boss_client::OutcomeUnknown>().is_some()
        {
            return Self::EngineUnavailable(format!("{err:#}"));
        }
        Self::Internal(err)
    }

    pub(crate) fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    pub(crate) fn engine_unavailable(message: impl Into<String>) -> Self {
        Self::EngineUnavailable(message.into())
    }

    pub(crate) fn application(message: impl Into<String>) -> Self {
        Self::Application(message.into())
    }

    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }

    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::Failed(_) => ExitCode::from(1),
            Self::Usage(_) => ExitCode::from(2),
            Self::NotFound(_) => ExitCode::from(3),
            Self::Conflict(_) => ExitCode::from(4),
            Self::EngineUnavailable(_) => ExitCode::from(5),
            Self::Application(_) => ExitCode::from(6),
            Self::Internal(_) => ExitCode::from(7),
            Self::Exit { code, .. } => ExitCode::from(*code),
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage(message)
            | Self::Failed(message)
            | Self::NotFound(message)
            | Self::Conflict(message)
            | Self::EngineUnavailable(message)
            | Self::Application(message)
            | Self::Exit { message, .. } => f.write_str(message),
            Self::Internal(err) => write!(f, "{err:#}"),
        }
    }
}

pub(crate) struct RunContext {
    pub(crate) output_mode: OutputMode,
    pub(crate) quiet: bool,
    pub(crate) allow_input: bool,
    pub(crate) discovery: Discovery,
    /// Mirror of the global `--no-autostart` flag. Gates per-work-item
    /// auto-dispatch (`boss chore create --no-autostart` → engine
    /// creates the chore in `todo` but does not spin up a worker for
    /// it). It does NOT affect transparent engine startup — that is
    /// governed by `--no-engine-autostart` via `discovery.autostart`.
    pub(crate) no_autostart: bool,
}

#[tokio::main]
pub async fn run() -> ExitCode {
    let cli = Cli::parse();
    match run_cli(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            err.exit_code()
        }
    }
}

pub(crate) async fn run_cli(cli: Cli) -> Result<(), CliError> {
    match cli.command {
        Commands::Activity(args) => {
            let ctx = RunContext::from_flags(&cli.global)?;
            activity_cmds::run_activity_command(args, &ctx).await
        }
        Commands::Candidate { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            candidate_commands::run(command, &ctx).await
        }
        Commands::Reference => run_reference_command(&cli.global),
        Commands::Product { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_product_command(command, &ctx).await
        }
        Commands::Project { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_project_command(command, &ctx).await
        }
        Commands::Task { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_task_command(command, &ctx).await
        }
        Commands::Chore { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_chore_command(command, &ctx).await
        }
        Commands::Comment { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_comment_command(command, &ctx).await
        }
        Commands::Decision { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_decision_command(command, &ctx).await
        }
        Commands::Idea { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_idea_command(command, &ctx).await
        }
        Commands::Automation { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_automation_command(command, &ctx).await
        }
        Commands::Attention { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_attention_command(command, &ctx).await
        }
        Commands::Capture(args) => {
            let ctx = RunContext::from_flags(&cli.global)?;
            capture::run_capture_command(*args, &ctx).await
        }
        Commands::Attach(args) => {
            let ctx = RunContext::from_flags(&cli.global)?;
            attach::run_attach_command(args, &ctx).await
        }
        Commands::Propose(args) => {
            let ctx = RunContext::from_flags(&cli.global)?;
            propose::run_propose_command(args, &ctx).await
        }
        Commands::Context => {
            let ctx = RunContext::from_flags(&cli.global)?;
            context::run_context_command(&ctx).await
        }
        Commands::Pr { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            pr::run_pr_command(command, &ctx).await
        }
        Commands::Ci { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            ci::run_ci_command(command, &ctx).await
        }
        Commands::Handoff { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            handoff::run_handoff_command(command, &ctx).await
        }
        Commands::Gatekeeper { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            gatekeeper::run(command, &ctx).await
        }
        Commands::Coordinator { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            coordinator::run_coordinator_command(command, &ctx).await
        }
        Commands::Guidance { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            guidance::run_guidance_command(command, &ctx).await
        }
        Commands::Engine { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_engine_command(command, &ctx).await
        }
        Commands::Uninstall(args) => run_uninstall_command(args, &cli.global).await,
        Commands::Shake(args) => run_shake_command(args, &cli.global).await,
        Commands::Release => run_release_command(&cli.global).await,
        Commands::Github { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_github_command(command, &ctx).await
        }
        Commands::Editorial { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            run_editorial_command(command, &ctx).await
        }
        Commands::Report { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            report::run(command, &ctx).await
        }
        Commands::Execution { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            execution_cmds::run(command, &ctx).await
        }
        Commands::Cost { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            cost_cmds::run_cost_command(command, &ctx).await
        }
        Commands::Runs { command } => {
            let ctx = RunContext::from_flags(&cli.global)?;
            cost_cmds::run_runs_command(command, &ctx).await
        }
    }
}

pub(crate) fn run_reference_command(flags: &GlobalFlags) -> Result<(), CliError> {
    let output_mode = if flags.json {
        OutputMode::Json
    } else {
        OutputMode::Human
    };
    let reference = build_cli_reference()?;

    match output_mode {
        OutputMode::Human => print_cli_reference_human(&reference).map_err(CliError::internal)?,
        OutputMode::Json => {
            serde_json::to_writer_pretty(io::stdout().lock(), &reference).map_err(CliError::internal)?;
            println!();
        }
    }

    Ok(())
}

pub(crate) fn build_cli_reference() -> Result<CliReferenceDocument, CliError> {
    let command = Cli::command().color(clap::ColorChoice::Never);
    let mut commands = Vec::new();
    collect_cli_reference_sections(command, Vec::new(), &mut commands)?;

    Ok(CliReferenceDocument {
        cli: "boss",
        usage_rules: vec![
            "For agent use, prefer non-interactive commands with --json --no-input.",
            "Treat this reference output as the authoritative current CLI surface for this build.",
            "Do not use boss ... --help for syntax discovery when this reference is available.",
            "Omit --socket-path unless you explicitly need a non-default socket.",
            "Omit --no-autostart unless you explicitly need to suppress worker auto-dispatch on `task create` / `chore create` (also gates the auto-spawned `kind=design` seed task on `project create`). --no-autostart does NOT prevent the CLI from transparently starting the engine — the engine is always needed to track work. To forbid transparent engine startup, use --no-engine-autostart (independent of --no-autostart).",
            "Kind-agnostic verbs (show, update, move, delete, restore, depend, bind-pr, link-external, unlink-external) accept any leaf work item id under either `boss task` or `boss chore` — a chore is a kind of task. Use whichever noun reads more naturally for the call site; the engine resolves the kind from the id.",
            "Kind-specific verbs (create, create-many, list, reorder) stay split by kind because their inputs and filters genuinely differ (e.g. tasks have a project, chores don't; reorder is project-task-only).",
        ],
        selector_semantics: vec![
            "Product selectors accept a product id, slug, or 1-based interactive index. For agent use, prefer slug or id, not numeric indexes.",
            "Project selectors accept a project id, slug, short id (#42 or 42), or 1-based interactive index within the selected product. For agent use, prefer slug, short id, or primary id; avoid numeric indexes.",
            "Task and chore selectors accept: (1) primary id (task_…); (2) friendly short id — `T<n>` / `t<n>` / `42` / `#42` within the context product, or `boss/42` / `boss/#42` for a specific product. Projects accept `P<n>` / `p<n>` in the same position. For agent use, prefer the short id form (T-prefix or #42) when talking to a human, and the primary id when calling other engine RPCs.",
            "Idea selectors accept `I<n>` (e.g. `I1`, requires --product to identify the namespace) or the canonical `idea_…` id. Ideas are not work items — they have no T/D/A-namespace overlap and are never resolved through `boss task`/`boss chore`.",
            "Kind-agnostic verbs (show, update, move, delete, restore, depend, bind-pr, link-external, unlink-external) accept any leaf work item id under either `boss task` or `boss chore` — a chore is a kind of task. Use whichever noun reads more naturally for the call site; the engine resolves the kind from the id.",
            "Kind-specific verbs (create, create-many, list, reorder) stay split by kind because their inputs and filters genuinely differ (e.g. tasks have a project, chores don't; reorder is project-task-only).",
        ],
        status_semantics: vec![
            "Task and chore status uses the board (kanban) names: backlog, doing, review, done, blocked, archived. These are the canonical values shown in --status help and emitted in --json.",
            "The legacy stored names are accepted as aliases on input: todo->backlog, active->doing, in_review (or in-review)->review. They remain how rows are stored, so --json/human output always shows the board name regardless of how a row was set.",
            "boss task|chore update --status and --status list filters accept either vocabulary; boss task|chore move --to backlog|doing|review|done|blocked|archived (legacy names also accepted).",
            "archived is a terminal status for leaf work items (tasks/chores), distinct from delete: `boss task|chore update --status archived` (or `move --to archived`) marks a row as no longer relevant while keeping it queryable — it is NOT soft-deleted (deleted_at stays NULL) and leaves the kanban board the same way an archived project does. It can be reached from any non-terminal status, and moving it back to backlog (`--status backlog` / `--to backlog`) un-archives it. An automated archive (any non-human actor) must supply `--archived-reason`; a human archive may omit it. Archived rows are hidden from `boss task|chore list` by default; pass `--include-archived` or filter `--status archived` explicitly to see them.",
            "Product move/delete: --to active|paused|archived. delete is a soft archive (sets status=archived).",
            "Project move/delete: --to planned|active|blocked|done|archived. delete is a soft archive (sets status=archived).",
            "Task/chore delete is a soft delete (sets deleted_at). Recover an accidentally deleted leaf work item with `boss task restore <id>` (alias `undelete`); it clears deleted_at and is idempotent. Find tombstoned rows to restore with `boss task list --deleted` / `boss chore list --deleted`.",
        ],
        workflow_guidance: vec![
            "Use the current UI or conversational context first when deciding where new work belongs.",
            "If you need to compare against existing projects in a product, use boss project list --product <product-selector> --json --no-input.",
            "If the work fits an existing project, create a task in that project.",
            "If it does not fit an existing project and is small and self-contained, create a chore.",
            "If it does not fit an existing project and is broad, ambiguous, investigative, or multi-stage, create a project.",
            "`boss project create` auto-spawns a `kind=design` seed task under the new project (surfaced as `design_task` in the --json response). Do NOT follow up by filing a parallel \"Design\" task; populate the brief by running `boss task update <design_task.id> --description ...` on the seed task. Use `--no-autostart` on `project create` if you want to author the brief before the engine dispatches a worker against the seed task. Use `--no-design-task` for non-design-shaped projects (postmortems, checklists, milestone aggregators) where no seed task is needed; the project is filed with zero child tasks.",
            "Revision tasks (`boss task create-revision`): the engine auto-sequences revisions on the same parent PR — filing a new revision while a prior one is still in flight is SAFE; they run in order with no workspace clobbering. File revisions normally and let them autostart. Do NOT defensively pass `--no-autostart` on `create-revision`, and do NOT wait for the prior revision to land before filing the next, UNLESS the user explicitly asked to queue without dispatching. The pre-filing check (parent PR still open and unmerged) remains required as always.",
        ],
        commands,
    })
}

pub(crate) fn collect_cli_reference_sections(
    command: clap::Command,
    path: Vec<String>,
    sections: &mut Vec<CliReferenceSection>,
) -> Result<(), CliError> {
    let mut current_path = path;
    current_path.push(command.get_name().to_owned());

    sections.push(CliReferenceSection {
        path: current_path.join(" "),
        help: render_command_help(command.clone())?,
    });

    for subcommand in command.get_subcommands() {
        collect_cli_reference_sections(subcommand.clone(), current_path.clone(), sections)?;
    }

    Ok(())
}

pub(crate) fn render_command_help(mut command: clap::Command) -> Result<String, CliError> {
    command = command.color(clap::ColorChoice::Never);
    let mut buffer = Vec::new();
    command.write_long_help(&mut buffer).map_err(CliError::internal)?;
    let help = String::from_utf8(buffer).map_err(CliError::internal)?;
    Ok(help.trim().to_owned())
}

pub(crate) fn print_cli_reference_human(reference: &CliReferenceDocument) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Boss CLI reference:")?;
    writeln!(stdout)?;
    print_reference_list(&mut stdout, "General rules", &reference.usage_rules)?;
    print_reference_list(&mut stdout, "Selector semantics", &reference.selector_semantics)?;
    print_reference_list(&mut stdout, "Status semantics", &reference.status_semantics)?;
    print_reference_list(&mut stdout, "Workflow guidance", &reference.workflow_guidance)?;
    writeln!(stdout, "Command help:")?;
    for section in &reference.commands {
        writeln!(stdout, "[{}]", section.path)?;
        writeln!(stdout, "{}", section.help)?;
        writeln!(stdout)?;
    }
    Ok(())
}

pub(crate) fn print_reference_list(writer: &mut impl Write, title: &str, items: &[&str]) -> io::Result<()> {
    writeln!(writer, "{title}:")?;
    for item in items {
        writeln!(writer, "- {item}")?;
    }
    writeln!(writer)?;
    Ok(())
}

impl RunContext {
    pub(crate) fn from_flags(flags: &GlobalFlags) -> Result<Self, CliError> {
        let allow_input = !flags.no_input && io::stdin().is_terminal() && io::stdout().is_terminal();
        let discovery = Discovery::from_env(flags.socket_path.as_deref())
            .map_err(CliError::internal)?
            .with_autostart(!flags.no_engine_autostart)
            .with_retry_overrides(flags.no_retry, flags.engine_max_wait);

        Ok(Self {
            output_mode: if flags.json {
                OutputMode::Json
            } else {
                OutputMode::Human
            },
            quiet: flags.quiet,
            allow_input,
            discovery,
            no_autostart: flags.no_autostart,
        })
    }
}
