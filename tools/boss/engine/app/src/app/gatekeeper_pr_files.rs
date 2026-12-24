//! Complete pull request reads for the background coordinator, and the rule
//! that depends on them: a project plan is approved only once the whole design
//! document it was checked against has been handed to the reviewing turn.
//!
//! Both sit behind `bg_coordinator_pr_file_read`. The verb itself is refused
//! in `background_confinement` while that switch is off.

use super::*;
use boss_engine_pr_diff::{PrFileReadSession, ReadCoverage};
use boss_protocol::{GatekeeperRefusal, GatekeeperResolution, PrDiffFileStatus, PrDiffView, ProjectPlanReviewVerdict};
use boss_work_db::gatekeeper_guard::{GatekeeperBinding, GatekeeperError};

/// What the reviewer can still do when an approval is refused.
const OTHER_VERDICTS: &str = "`--verdict request-changes` and `--verdict escalate` remain available.";

/// How many unread page numbers a refusal spells out.
const MAX_NAMED_PAGES: usize = 10;

fn read_session(binding: &GatekeeperBinding) -> PrFileReadSession {
    PrFileReadSession {
        event_id: binding.event_id.clone(),
        spawn_token: binding.spawn_token.clone(),
    }
}

/// Serve one page of the active event's pull request. The caller has already
/// authenticated the background coordinator and matched the event.
pub(super) async fn handle_read(ctx: Dispatch, binding: GatekeeperBinding, path: Option<String>, page: Option<u32>) {
    match read_page(&ctx, &binding, path.as_deref(), page.unwrap_or(1)).await {
        Ok(page) => send_response(&ctx.sink, &ctx.request_id, FrontendEvent::GatekeeperPrFilePage { page }),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, &error),
    }
}

async fn read_page(
    ctx: &Dispatch,
    binding: &GatekeeperBinding,
    path: Option<&str>,
    page: u32,
) -> Result<boss_protocol::GatekeeperPrFilePage> {
    let (_, pr_url) = event_task_and_pr(ctx, binding)?;
    let pr_url = pr_url.context("the active event's work item has no pull request to read")?;
    let page = boss_gh_telemetry::scope(
        boss_gh_telemetry::callers::REQUEST_HANDLER,
        ctx.server_state
            .pr_files
            .read_page(&read_session(binding), &pr_url, path, page),
    )
    .await?;
    Ok(page)
}

/// The active event's work item and the pull request it is bound to now, which
/// may have been published after the event was queued.
fn event_task_and_pr(ctx: &Dispatch, binding: &GatekeeperBinding) -> Result<(WorkItem, Option<String>)> {
    let event = ctx
        .work_db
        .get_gatekeeper_event(&binding.event_id)?
        .context("the active event no longer exists")?;
    let item = ctx.work_db.get_work_item(&event.work_item_id)?;
    let pr_url = ctx.work_db.pr_url_for_review(&item);
    Ok((item, pr_url))
}

/// Refuse a project plan approval unless every page of the design document, at
/// the pull request's live head, was served to this turn. Anything that leaves
/// that unproven refuses the approval too.
pub(super) async fn verify_design_doc_read_before_approval(
    ctx: &Dispatch,
    binding: &GatekeeperBinding,
    resolution: &GatekeeperResolution,
) -> Result<()> {
    let approving = matches!(
        resolution,
        GatekeeperResolution::ProjectPlanReview {
            verdict: ProjectPlanReviewVerdict::Approve | ProjectPlanReviewVerdict::MergeSignoff,
            ..
        } | GatekeeperResolution::ProjectPlanMergeSignoff { .. }
    );
    if !approving
        || !ctx
            .server_state
            .feature_flags
            .is_enabled(boss_feature_flags::BG_COORDINATOR_PR_FILE_READ_FLAG)
    {
        return Ok(());
    }
    let (item, pr_url) = event_task_and_pr(ctx, binding)?;
    let Some(pr_url) = pr_url else {
        return Err(refusal(
            "the design task has no pull request, so the design document cannot be read. Request changes asking for \
             the document's pull request to be published and the plan resubmitted",
        ));
    };
    let pr = match boss_gh_telemetry::scope(
        boss_gh_telemetry::callers::REQUEST_HANDLER,
        ctx.server_state.pr_files.changed_files(&pr_url),
    )
    .await
    {
        Ok(pr) => pr,
        Err(error) => {
            return Err(refusal(&format!(
                "the design pull request could not be checked against what was read ({error})"
            )));
        }
    };
    let design_doc_path = project_design_doc_path(ctx, &item)?;
    let documents = design_documents(&pr, design_doc_path.as_deref());
    if documents.is_empty() {
        return Err(refusal(&format!(
            "no design document was found among the files changed by {pr_url}"
        )));
    }
    let session = read_session(binding);
    let unread: Vec<String> = documents
        .into_iter()
        .filter_map(|path| match ctx.server_state.pr_files.coverage(&session, &pr, path) {
            ReadCoverage::Complete => None,
            ReadCoverage::Unread => Some(format!("`{path}` (no page read)")),
            ReadCoverage::Partial {
                unread_pages,
                total_pages,
            } => Some(format!(
                "`{path}` (unread pages {} of {total_pages})",
                name_pages(&unread_pages)
            )),
        })
        .collect();
    if unread.is_empty() {
        return Ok(());
    }
    Err(refusal(&format!(
        "the design document was not read in full at pull request head {}: {}. Read every page with \
         `boss gatekeeper pr-content {} --path <path> --page <n>`, then decide",
        pr.head_sha,
        unread.join(", "),
        binding.event_id,
    )))
}

fn refusal(reason: &str) -> anyhow::Error {
    anyhow::Error::new(GatekeeperError {
        reason: GatekeeperRefusal::InvalidResolution,
        message: format!("This plan cannot be approved: {reason}. {OTHER_VERDICTS}"),
    })
}

fn name_pages(pages: &[u32]) -> String {
    let mut named: Vec<String> = pages.iter().take(MAX_NAMED_PAGES).map(u32::to_string).collect();
    if pages.len() > MAX_NAMED_PAGES {
        named.push(format!("and {} more", pages.len() - MAX_NAMED_PAGES));
    }
    named.join(", ")
}

fn project_design_doc_path(ctx: &Dispatch, item: &WorkItem) -> Result<Option<String>> {
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = item else {
        return Ok(None);
    };
    let Some(project_id) = task.project_id.as_deref() else {
        return Ok(None);
    };
    Ok(ctx.work_db.get_project(project_id)?.design_doc_path)
}

/// The documents a plan must be checked against: the project's recorded design
/// document when this pull request carries it, otherwise every Markdown file
/// the pull request leaves in place, since the record is optional and can name
/// an older document.
fn design_documents<'a>(pr: &'a PrDiffView, design_doc_path: Option<&str>) -> Vec<&'a str> {
    let present = || {
        pr.files
            .iter()
            .filter(|file| file.status != PrDiffFileStatus::Deleted)
            .map(|file| file.path.as_str())
    };
    let recorded = design_doc_path
        .map(|path| path.trim().trim_start_matches('/'))
        .and_then(|recorded| present().find(|path| *path == recorded));
    match recorded {
        Some(path) => vec![path],
        None => present()
            .filter(|path| {
                std::path::Path::new(path).extension().is_some_and(|extension| {
                    extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("mdx")
                })
            })
            .collect(),
    }
}
