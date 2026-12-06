//! Structured-first creation pipeline for Attentions
//! (design: `tools/boss/docs/designs/attentions.md`, "Creation pipeline").
//!
//! Two structured producers feed the engine-owned store
//! ([`WorkDb::reconcile_attentions`]):
//!
//! - **Questions** — a `kind=design` worker emits a sibling questions
//!   manifest at `<slug>.attentions.json` next to its design doc. When the
//!   design PR is detected (or merged), [`reconcile_design_doc_questions`]
//!   fetches the manifest from the PR branch, parses it, and upserts a
//!   `question|{project_id}|doc:{path}` group plus its members.
//! - **Followups** — an implementation worker **writes** a JSON array of
//!   followups to the engine-owned structured-output artifact (see
//!   [`crate::structured_output`]). At completion, [`reconcile_task_followups`]
//!   reads + schema-validates that file and upserts a `followup|{task_id}`
//!   group. A `FOLLOWUPS:` sentinel + fenced JSON array in the transcript tail
//!   is kept as a **transitional fallback** (covering remote workers, whose
//!   artifact is written on the remote host, and any artifact-write failure)
//!   and can be removed once the artifact path is proven. Both of these are
//!   themselves demoted to a counted fallback ahead of a `followup_task`
//!   worker-proposal row when `followup_proposals_seam` is on — see
//!   [`reconcile_task_followups`]'s own doc and
//!   `worker-proposal-api-replace-fragile-worker-to-engine-seams.md`
//!   (implementation task 10).
//!
//! Both paths are content-idempotent: re-detecting the same PR or
//! re-emitting the same block never appends duplicate members (the dedup
//! lives in [`WorkDb::reconcile_attentions`]). Extraction backstops for
//! manifest-less docs / sentinel-less transcripts are a separate, flag-gated
//! concern — [`extract_doc_questions_backstop`] and
//! [`extract_followups_backstop`] — disabled by default.

use std::path::Path;
use std::time::Duration;

use boss_protocol::{Attention, AttentionGroup, CreateAttentionInput};
use boss_transcript_markdown::TranscriptEventKind;
use serde::Deserialize;

use crate::claude_client::{self, CallConfig, Message, MessagesRequest};
use crate::design_detector;
use crate::driver::AgentDriver;
use crate::structured_output::StructuredOutputKind;
use crate::utility_model::{self, UtilityTask};
use crate::work::WorkDb;

// ── Backstop: utility-model constants ────────────────────────────────────────
//
// The model and endpoint are no longer pinned here — they come from the
// engine's UtilityModel provider (`UtilityTask::AttentionsBackstop`),
// which still honours the per-feature `BOSS_BACKSTOP_API_KEY` billing bucket.
// What remains below is the shape of the call, which is this feature's own.

const BACKSTOP_MAX_TOKENS: u32 = 2048;
const BACKSTOP_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum number of transcript characters fed to the supervisor pass.
const BACKSTOP_TRANSCRIPT_TAIL_CHARS: usize = 8_000;
/// Maximum number of questions the backstop will emit from one doc.
const BACKSTOP_MAX_QUESTIONS: usize = 20;

/// One entry of a `<slug>.attentions.json` questions manifest.
#[derive(Debug, Clone, Deserialize)]
struct QuestionManifestEntry {
    /// `yes_no` | `multiple_choice` | `prompt`.
    question_type: String,
    /// The question shown to the human.
    prompt: String,
    /// Choices for `multiple_choice`; ignored for other types.
    #[serde(default)]
    choices: Option<Vec<String>>,
    /// Heading slug the question pertains to (drives inline placement).
    #[serde(default)]
    anchor: Option<String>,
}

/// One entry of a `FOLLOWUPS:` block.
#[derive(Debug, Clone, Deserialize)]
struct FollowupEntry {
    /// Pre-fills the task name (required).
    proposed_name: String,
    #[serde(default)]
    proposed_description: Option<String>,
    /// `trivial` … `max`; passed through untouched.
    #[serde(default)]
    proposed_effort: Option<String>,
    /// `task` | `chore` | `project`; dropped if not one of those.
    #[serde(default)]
    proposed_work_kind: Option<String>,
    #[serde(default)]
    rationale: Option<String>,
}

// ── Shared reconcile result handling ─────────────────────────────────────────

/// Run [`WorkDb::reconcile_attentions`] and apply the result handling every
/// structured/backstop producer shares: on a non-empty create set, emit an
/// `info!` via `log_created` (passed the group and the newly created count);
/// on error, emit a `warn!` via `log_err`. The two closures own the
/// call-site-specific tracing field set and log message, so the distinct
/// messages and `task_id`/`project_id` vs `work_item_id`/`execution_id`
/// context are preserved. Returns the group + newly created members, or `None`
/// when nothing was reconciled or the reconcile failed (failures are logged
/// and swallowed so they never mask the surrounding transition).
fn reconcile_and_log(
    work_db: &WorkDb,
    inputs: Vec<CreateAttentionInput>,
    log_created: impl FnOnce(&AttentionGroup, usize),
    log_err: impl FnOnce(&anyhow::Error),
) -> Option<(AttentionGroup, Vec<Attention>)> {
    match work_db.reconcile_attentions(inputs) {
        Ok(Some((group, created))) => {
            if !created.is_empty() {
                log_created(&group, created.len());
            }
            Some((group, created))
        }
        Ok(None) => None,
        Err(err) => {
            log_err(&err);
            None
        }
    }
}

// ── Questions: design-doc manifest ──────────────────────────────────────────

/// Fired from `completion::finalize_pr_transition` for a `kind=design` task.
/// Scans the PR for its single design doc, fetches the sibling
/// `<slug>.attentions.json` from the PR branch, and upserts the question
/// group + members. Returns the group and the members newly inserted on this
/// call (so the caller can push `AttentionCreated`), or `None` when there is
/// no manifest / no new questions. All failures are logged and swallowed —
/// they must never mask the surrounding PR transition.
pub async fn reconcile_design_doc_questions(
    work_db: &WorkDb,
    task_id: &str,
    project_id: &str,
    pr_url: &str,
    merged: bool,
) -> Option<(AttentionGroup, Vec<Attention>)> {
    let scan = design_detector::scan_pr(task_id, pr_url).await?;
    let doc_path = scan.doc_path?;
    let manifest_path = sibling_manifest_path(&doc_path)?;
    let (owner, repo) = match parse_owner_repo_from_pr_url(pr_url) {
        Some(or) => or,
        None => {
            tracing::warn!(
                task_id,
                pr_url,
                "attentions detector: cannot parse owner/repo from PR URL; skipping question manifest"
            );
            return None;
        }
    };

    // Prefer the head branch while the PR is open (the doc lives there);
    // prefer the base branch once merged (the head may be deleted). Try both
    // so a fast create-and-merge still resolves.
    let mut branches: Vec<String> = Vec::new();
    let (primary, secondary) = if merged {
        (scan.base_ref_name.clone(), scan.head_ref_name.clone())
    } else {
        (scan.head_ref_name.clone(), scan.base_ref_name.clone())
    };
    for b in [primary, secondary].into_iter().flatten() {
        if !b.is_empty() && !branches.contains(&b) {
            branches.push(b);
        }
    }

    let mut found: Option<(String, String)> = None;
    for branch in &branches {
        match boss_github::contents::fetch_repo_file(&owner, &repo, &manifest_path, branch).await {
            Ok(Some(content)) => {
                found = Some((content, branch.clone()));
                break;
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    task_id,
                    manifest_path,
                    branch,
                    ?err,
                    "attentions detector: failed to fetch question manifest"
                );
            }
        }
    }
    let (raw, branch) = found?;

    let entries = match parse_question_manifest(&raw) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(
                task_id,
                manifest_path,
                ?err,
                "attentions detector: question manifest is not valid JSON; skipping"
            );
            return None;
        }
    };

    let repo_remote_url = format!("https://github.com/{owner}/{repo}");
    let inputs: Vec<CreateAttentionInput> = entries
        .iter()
        .filter_map(|entry| build_question_input(entry, project_id, task_id, &doc_path, &repo_remote_url, &branch))
        .collect();
    if inputs.is_empty() {
        return None;
    }

    reconcile_and_log(
        work_db,
        inputs,
        |group, new_members| {
            tracing::info!(
                task_id,
                project_id,
                group_id = %group.id,
                new_members,
                "attentions detector: upserted design-doc question group"
            );
        },
        |err| {
            tracing::warn!(
                task_id,
                project_id,
                ?err,
                "attentions detector: failed to reconcile design-doc questions"
            );
        },
    )
}

/// Build a `question` [`CreateAttentionInput`] from a manifest entry, or
/// `None` when the entry is malformed (unknown `question_type`, empty prompt,
/// or a `multiple_choice` with no choices). Filtering here keeps the store's
/// batch reconcile from aborting on a single bad entry.
fn build_question_input(
    entry: &QuestionManifestEntry,
    project_id: &str,
    task_id: &str,
    doc_path: &str,
    repo_remote_url: &str,
    branch: &str,
) -> Option<CreateAttentionInput> {
    let question_type = entry.question_type.trim();
    if !matches!(question_type, "yes_no" | "multiple_choice" | "prompt") {
        tracing::warn!(
            question_type,
            "attentions detector: skipping manifest entry with unknown question_type"
        );
        return None;
    }
    if entry.prompt.trim().is_empty() {
        return None;
    }
    let choice_options = if question_type == "multiple_choice" {
        let choices = entry.choices.as_ref().filter(|c| !c.is_empty())?;
        Some(serde_json::to_string(choices).ok()?)
    } else {
        None
    };
    let anchor = entry
        .anchor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Some(
        CreateAttentionInput::builder()
            .kind("question")
            .association_project_id(project_id)
            .source_kind("design_doc")
            .source_task_id(task_id)
            .source_doc_path(doc_path)
            .source_doc_repo_remote_url(repo_remote_url)
            .source_doc_branch(branch)
            .question_type(question_type)
            .prompt_text(entry.prompt.trim())
            .maybe_choice_options(choice_options)
            .maybe_source_anchor(anchor)
            .confidence_source("structured")
            .build(),
    )
}

/// Parse a `<slug>.attentions.json` manifest body (a JSON array of entries).
fn parse_question_manifest(raw: &str) -> serde_json::Result<Vec<QuestionManifestEntry>> {
    serde_json::from_str(raw)
}

/// `tools/boss/docs/designs/foo.md` → `tools/boss/docs/designs/foo.attentions.json`.
/// `None` when `doc_path` does not end in `.md` / `.markdown`.
fn sibling_manifest_path(doc_path: &str) -> Option<String> {
    let stem = doc_path
        .strip_suffix(".markdown")
        .or_else(|| doc_path.strip_suffix(".md"))?;
    Some(format!("{stem}.attentions.json"))
}

/// `https://github.com/OWNER/REPO/pull/123` → `("OWNER", "REPO")`.
fn parse_owner_repo_from_pr_url(pr_url: &str) -> Option<(String, String)> {
    let (owner, repo) = git_utils::repo_slug::parse_github_owner_repo(pr_url).ok()?;
    Some((owner.to_owned(), repo.to_owned()))
}

// ── Followups: transcript-tail sentinel ─────────────────────────────────────

/// Fired from `completion::finalize_pr_transition` for any completing work
/// item. Reads followups from the engine-owned structured-output artifact
/// (PRIMARY) — schema-validated as a `FollowupEntry` JSON array — and upserts
/// a `followup|{work_item_id}` group. Falls back to scraping a `FOLLOWUPS:`
/// block from the transcript tail (TRANSITIONAL) when the artifact is absent
/// or malformed. Returns the group + newly-inserted members, or `None` when
/// there is no artifact/transcript, no block, or no new followups.
///
/// Followups are **optional**: an absent artifact means "no followups" (the
/// normal case), and a *malformed* artifact is logged and treated as a
/// fall-through to the transcript — never a re-prompt. This reconcile must
/// never mask the surrounding PR transition, and the producing worker's
/// terminal act is opening its PR, so re-prompting here is structurally
/// wrong. All failures are logged and swallowed.
///
/// Design implementation task 10
/// (`worker-proposal-api-replace-fragile-worker-to-engine-seams.md`): when
/// `followup_proposals_seam` is on, the caller
/// (`completion::pr_transition::finalize_pr_transition`) checks for an
/// existing `followup_task` proposal on the execution *before* calling this
/// function at all, and skips the call entirely when one exists —
/// `boss propose followup-task` already upserted the member into the
/// `followup` attention group synchronously at submission time
/// (`crate::work::proposal_apply::stage_followup_task_in_transaction`), so
/// this artifact/sentinel scrape only ever runs as a counted fallback now.
/// This function itself is unaware of the flag; it always does the same
/// artifact-then-sentinel read it always has.
pub async fn reconcile_task_followups(
    work_db: &WorkDb,
    work_item_id: &str,
    execution_id: &str,
    structured_output_dir: Option<&Path>,
    transcript_path: Option<&str>,
) -> Option<(AttentionGroup, Vec<Attention>)> {
    let entries = match read_followups_artifact(structured_output_dir, execution_id) {
        Some(entries) => entries,
        None => {
            let path = transcript_path?;
            let jsonl = match tokio::fs::read_to_string(path).await {
                Ok(jsonl) => jsonl,
                Err(err) => {
                    tracing::debug!(
                        execution_id,
                        path,
                        ?err,
                        "attentions detector: could not read transcript for followups"
                    );
                    return None;
                }
            };
            let driver = crate::driver_transcript::driver_for_spawned_execution(work_db, execution_id);
            let assistant_text = extract_assistant_text(driver.as_deref(), &jsonl);
            followups_from_driver_fallback(
                crate::driver_transcript::driver_or_default(driver.as_deref()),
                &assistant_text,
                execution_id,
            )
        }
    };
    if entries.is_empty() {
        return None;
    }

    let inputs: Vec<CreateAttentionInput> = entries
        .iter()
        .filter_map(|entry| build_followup_input(entry, work_item_id, execution_id))
        .collect();
    if inputs.is_empty() {
        return None;
    }

    reconcile_and_log(
        work_db,
        inputs,
        |group, new_members| {
            tracing::info!(
                work_item_id,
                execution_id,
                group_id = %group.id,
                new_members,
                "attentions detector: upserted task followup group"
            );
        },
        |err| {
            tracing::warn!(
                work_item_id,
                execution_id,
                ?err,
                "attentions detector: failed to reconcile task followups"
            );
        },
    )
}

/// Build a `followup` [`CreateAttentionInput`], or `None` when the entry has
/// no name. An unknown `proposed_work_kind` is dropped (left to the store
/// default) rather than rejected.
fn build_followup_input(entry: &FollowupEntry, work_item_id: &str, execution_id: &str) -> Option<CreateAttentionInput> {
    let name = entry.proposed_name.trim();
    if name.is_empty() {
        return None;
    }
    let work_kind = entry
        .proposed_work_kind
        .as_deref()
        .map(str::trim)
        .filter(|s| matches!(*s, "task" | "chore" | "project"))
        .map(str::to_owned);
    let effort = entry
        .proposed_effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let description = entry
        .proposed_description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let rationale = entry
        .rationale
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Some(
        CreateAttentionInput::builder()
            .kind("followup")
            .association_task_id(work_item_id)
            .source_kind("task_transcript")
            .source_task_id(work_item_id)
            .source_run_id(execution_id)
            .proposed_name(name)
            .maybe_proposed_description(description)
            .maybe_proposed_effort(effort)
            .maybe_proposed_work_kind(work_kind)
            .maybe_rationale(rationale)
            .confidence_source("structured")
            .build(),
    )
}

/// Read + validate the followups artifact (a `FollowupEntry` JSON array) from
/// the engine-owned structured-output dir. Returns:
/// - `None` when no dir is provided, the artifact is absent/empty (the normal
///   "no followups" case), or it is present-but-malformed.
///
/// A *malformed* artifact is logged at WARN and yields `None` so the caller
/// falls back to the transcript sentinel — followups are optional and best
/// effort, so a bad manifest must never block the PR transition or trigger a
/// re-prompt. An explicit empty array (`[]`) parses to `Some(vec![])`, which
/// the caller treats as "no followups" (and does NOT fall back to the
/// transcript — the worker deliberately recorded none).
fn read_followups_artifact(structured_output_dir: Option<&Path>, execution_id: &str) -> Option<Vec<FollowupEntry>> {
    let dir = structured_output_dir?;
    let raw = crate::structured_output::read(dir, execution_id, StructuredOutputKind::Followups)?;
    match serde_json::from_str::<Vec<FollowupEntry>>(&raw) {
        Ok(entries) => Some(entries),
        Err(err) => {
            tracing::warn!(
                execution_id,
                ?err,
                "attentions detector: followups artifact present but is not a valid \
                 FollowupEntry JSON array; falling back to the driver's transcript producer"
            );
            None
        }
    }
}

/// Concatenate the worker's assistant-authored text from a JSONL transcript.
/// We scan only assistant text (never the user prompt or tool output) so the
/// `FOLLOWUPS:` instructions in the worker's *prompt* can never be mistaken
/// for an emitted block.
/// `driver` is the resolved [`crate::driver::AgentDriver`] governing this
/// transcript's dialect (see [`crate::driver_transcript`]'s module doc for
/// why parsing every driver's native output with the Claude-only
/// `boss_transcript_markdown::parse_transcript` is wrong): `None` only when
/// the execution's driver could not be resolved, in which case the raw parse
/// is the same fallback every other post-hoc reader uses.
fn extract_assistant_text(driver: Option<&dyn AgentDriver>, jsonl: &str) -> String {
    crate::driver_transcript::parse_transcript_with_driver(driver, jsonl)
        .into_iter()
        .filter_map(|event| match event.kind {
            TranscriptEventKind::AssistantText(text) => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Recover followups from worker prose via `driver`'s fallback producer —
/// for the Claude driver, the `FOLLOWUPS:` sentinel plus the JSON array after
/// it (see `boss_engine_driver::claude::structured_output`).
///
/// Returns an empty `Vec` when the driver offers nothing, or when what it
/// offers does not validate: followups are optional and best effort, so a bad
/// payload must never block the PR transition.
fn followups_from_driver_fallback(driver: &dyn AgentDriver, text: &str, execution_id: &str) -> Vec<FollowupEntry> {
    driver
        .structured_output_fallback(StructuredOutputKind::Followups, text)
        .iter()
        .find_map(
            |candidate| match serde_json::from_str::<Vec<FollowupEntry>>(&candidate.payload) {
                Ok(entries) => Some(entries),
                Err(err) => {
                    tracing::warn!(
                        execution_id,
                        ?err,
                        "attentions detector: FOLLOWUPS block present but is not a valid \
                     FollowupEntry JSON array; ignoring"
                    );
                    None
                }
            },
        )
        .unwrap_or_default()
}

// ── Backstop: Questions extraction ───────────────────────────────────────────

/// Graceful-degradation backstop for docs that ship no `<slug>.attentions.json`
/// manifest. Scans the PR for a design doc, fetches its content, and extracts
/// list items from the "Risks / open questions" section as `prompt`-type
/// attentions with `confidence_source = extracted`. Only called when the
/// primary [`reconcile_design_doc_questions`] returned `None`.
///
/// All failures are logged and swallowed — the backstop must never mask the
/// surrounding completion path.
pub async fn extract_doc_questions_backstop(
    work_db: &WorkDb,
    task_id: &str,
    project_id: &str,
    pr_url: &str,
    merged: bool,
) -> Option<(AttentionGroup, Vec<Attention>)> {
    let scan = design_detector::scan_pr(task_id, pr_url).await?;
    let doc_path = scan.doc_path?;

    let (owner, repo) = match parse_owner_repo_from_pr_url(pr_url) {
        Some(or) => or,
        None => {
            tracing::warn!(
                task_id,
                pr_url,
                "attentions backstop (questions): cannot parse owner/repo from PR URL"
            );
            return None;
        }
    };

    let mut branches: Vec<String> = Vec::new();
    let (primary, secondary) = if merged {
        (scan.base_ref_name.clone(), scan.head_ref_name.clone())
    } else {
        (scan.head_ref_name.clone(), scan.base_ref_name.clone())
    };
    for b in [primary, secondary].into_iter().flatten() {
        if !b.is_empty() && !branches.contains(&b) {
            branches.push(b);
        }
    }

    let mut found: Option<(String, String)> = None;
    for branch in &branches {
        match boss_github::contents::fetch_repo_file(&owner, &repo, &doc_path, branch).await {
            Ok(Some(content)) => {
                found = Some((content, branch.clone()));
                break;
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    task_id,
                    doc_path,
                    branch,
                    ?err,
                    "attentions backstop (questions): failed to fetch design doc"
                );
            }
        }
    }
    let (doc_content, branch) = found?;

    let items = extract_risks_section_items(&doc_content);
    if items.is_empty() {
        return None;
    }

    let repo_remote_url = format!("https://github.com/{owner}/{repo}");
    let inputs: Vec<CreateAttentionInput> = items
        .into_iter()
        .take(BACKSTOP_MAX_QUESTIONS)
        .map(|item| {
            CreateAttentionInput::builder()
                .kind("question")
                .association_project_id(project_id)
                .source_kind("design_doc")
                .source_task_id(task_id)
                .source_doc_path(doc_path.as_str())
                .source_doc_repo_remote_url(repo_remote_url.as_str())
                .source_doc_branch(branch.as_str())
                .source_anchor("risks-open-questions")
                .question_type("prompt")
                .prompt_text(item.as_str())
                .confidence_source("extracted")
                .build()
        })
        .collect();

    reconcile_and_log(
        work_db,
        inputs,
        |group, new_members| {
            tracing::info!(
                task_id,
                project_id,
                group_id = %group.id,
                new_members,
                "attentions backstop (questions): upserted extracted question group"
            );
        },
        |err| {
            tracing::warn!(
                task_id,
                project_id,
                ?err,
                "attentions backstop (questions): failed to reconcile extracted questions"
            );
        },
    )
}

/// Extract list items from the first "Risks / open questions" section of a
/// markdown doc. Matches headings like "Risks / open questions", "Risks/Open
/// Questions", "Open Questions", "Risks", etc. (case-insensitive). Each
/// numbered or bulleted list item becomes one string; heading bold is stripped.
/// Returns an empty `Vec` when no matching section is found.
fn extract_risks_section_items(doc: &str) -> Vec<String> {
    let mut in_section = false;
    let mut items: Vec<String> = Vec::new();

    for line in doc.lines() {
        let trimmed = line.trim();

        // Detect ATX headings (`#`, `##`, etc.).
        if trimmed.starts_with('#') {
            let heading_text = trimmed.trim_start_matches('#').trim().to_lowercase();
            if is_risks_heading(&heading_text) {
                in_section = true;
                continue;
            } else if in_section {
                // Next heading terminates the section.
                break;
            }
            continue;
        }

        if !in_section {
            continue;
        }

        // Numbered list items: "1. text" or "1) text".
        if let Some(rest) = strip_numbered_list_prefix(trimmed) {
            let text = strip_markdown_bold(rest).trim().to_owned();
            if !text.is_empty() {
                items.push(text);
            }
            continue;
        }

        // Bulleted list items: "- text" or "* text" or "+ text".
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            let text = strip_markdown_bold(rest).trim().to_owned();
            if !text.is_empty() {
                items.push(text);
            }
        }
    }

    items
}

/// `true` when a heading text (already lowercased) looks like a Risks or
/// Open Questions section.
fn is_risks_heading(heading_lower: &str) -> bool {
    let normalised = heading_lower.replace(['/', '-', '_'], " ");
    let normalised = normalised.trim();
    matches!(
        normalised,
        "risks"
            | "open questions"
            | "open question"
            | "risks open questions"
            | "risks   open questions"
            | "risks and open questions"
    ) || normalised.contains("open question")
        || (normalised.contains("risk") && normalised.contains("question"))
}

/// Strip `N.` or `N)` list prefix from `s`, returning the rest or `None`.
fn strip_numbered_list_prefix(s: &str) -> Option<&str> {
    let mut bytes_consumed = 0usize;
    let bytes = s.as_bytes();
    // Consume leading ASCII digits.
    while bytes_consumed < bytes.len() && bytes[bytes_consumed].is_ascii_digit() {
        bytes_consumed += 1;
    }
    if bytes_consumed == 0 {
        return None;
    }
    match bytes.get(bytes_consumed) {
        Some(b'.') | Some(b')') => bytes_consumed += 1,
        _ => return None,
    }
    let rest = &s[bytes_consumed..];
    Some(rest.trim_start())
}

/// Remove markdown bold markers (`**…**` and `__…__`) from text, collapsing
/// whitespace only minimally so content is preserved.
fn strip_markdown_bold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let marker = if (c == '*' && chars.peek() == Some(&'*')) || (c == '_' && chars.peek() == Some(&'_')) {
            chars.next(); // consume second char
            Some(c)
        } else {
            None
        };
        if marker.is_none() {
            out.push(c);
        }
    }
    out
}

// ── Backstop: Followups supervisor extraction ─────────────────────────────────

/// Graceful-degradation backstop for workers that complete without emitting a
/// structured `FOLLOWUPS:` block. Reads the transcript tail and asks a
/// lightweight supervisor LLM to extract candidate followups, flagged
/// `confidence_source = extracted`. Only called when the primary
/// [`reconcile_task_followups`] returned `None`.
///
/// Requires the engine's [`UtilityModel`](crate::utility_model::UtilityModel)
/// provider to resolve a credential for [`UtilityTask::AttentionsBackstop`]
/// (`BOSS_BACKSTOP_API_KEY`, then the provider's base credential); logs a
/// warning and returns `None` when it cannot. All other failures are also
/// logged and swallowed.
///
/// Reaches the provider through the process-wide handle rather than a
/// parameter: this is called from the completion handler, several layers deep,
/// with no config in hand — the same reason `populator::install` exists.
pub async fn extract_followups_backstop(
    work_db: &WorkDb,
    work_item_id: &str,
    execution_id: &str,
    transcript_path: Option<&str>,
) -> Option<(AttentionGroup, Vec<Attention>)> {
    let path = transcript_path?;
    let jsonl = match tokio::fs::read_to_string(path).await {
        Ok(jsonl) => jsonl,
        Err(err) => {
            tracing::debug!(
                execution_id,
                path,
                ?err,
                "attentions backstop (followups): could not read transcript"
            );
            return None;
        }
    };

    // The transcript must be normalized through the run's own driver: an
    // un-normalized parse of a non-Claude rollout yields zero assistant turns
    // (see `driver_transcript::codex_rollout_yields_no_assistant_text_without_driver_normalization`),
    // which would make this backstop silently inert for every codex/grok run.
    // The lookup costs a SQLite round trip, dwarfed by the utility-model API
    // call this function goes on to make. The Claude pinning that's actually
    // intentional lives one level down, in `followups_from_driver_fallback`'s
    // parse of the utility model's own (always Claude-shaped) answer.
    let driver = crate::driver_transcript::driver_for_spawned_execution(work_db, execution_id);
    let assistant_text = extract_assistant_text(driver.as_deref(), &jsonl);
    if assistant_text.is_empty() {
        return None;
    }

    // Feed only the tail so the LLM call stays cheap.
    let tail = if assistant_text.len() > BACKSTOP_TRANSCRIPT_TAIL_CHARS {
        &assistant_text[assistant_text.len() - BACKSTOP_TRANSCRIPT_TAIL_CHARS..]
    } else {
        &assistant_text
    };

    let call = match utility_model::provider().resolve(UtilityTask::AttentionsBackstop) {
        Ok(call) => call,
        Err(err) => {
            tracing::warn!(
                execution_id,
                %err,
                "attentions backstop (followups): no utility-model credential; skipping"
            );
            return None;
        }
    };

    let prompt = build_followups_supervisor_prompt(tail);
    let request = MessagesRequest::builder()
        .model(call.model.clone())
        .max_tokens(BACKSTOP_MAX_TOKENS)
        .messages(vec![Message::user(prompt)])
        .build();
    let config = CallConfig::new(BACKSTOP_TIMEOUT).with_endpoint(call.endpoint.clone());

    let response = match claude_client::send_messages(&call.api_key, &request, &config).await {
        Ok(response) => response,
        Err(err) => {
            tracing::warn!(
                execution_id,
                %err,
                "attentions backstop (followups): Claude call failed"
            );
            return None;
        }
    };

    let response_text = response.first_text().unwrap_or_default();
    // The backstop always asks a Claude utility model for the same
    // `FOLLOWUPS:` block shape a Claude worker emits, regardless of which
    // driver ran the original execution — so the Claude driver's producer is
    // the right (and only correct) parser for its answer, not the run's own
    // driver.
    let entries = followups_from_driver_fallback(&crate::driver::ClaudeDriver, response_text, execution_id);
    if entries.is_empty() {
        return None;
    }

    let inputs: Vec<CreateAttentionInput> = entries
        .iter()
        .filter_map(|entry| {
            let mut input = build_followup_input(entry, work_item_id, execution_id)?;
            input.confidence_source = Some("extracted".to_owned());
            Some(input)
        })
        .collect();
    if inputs.is_empty() {
        return None;
    }

    reconcile_and_log(
        work_db,
        inputs,
        |group, new_members| {
            tracing::info!(
                work_item_id,
                execution_id,
                group_id = %group.id,
                new_members,
                "attentions backstop (followups): upserted extracted followup group"
            );
        },
        |err| {
            tracing::warn!(
                work_item_id,
                execution_id,
                ?err,
                "attentions backstop (followups): failed to reconcile extracted followups"
            );
        },
    )
}

fn build_followups_supervisor_prompt(transcript_tail: &str) -> String {
    format!(
        "You are a supervisor reviewing the final portion of a software-engineering agent's \
transcript. Extract any concrete follow-on work items the agent noticed but did not complete. \
Return ONLY a JSON array — no explanation, no markdown fences. Each element must have: \
\"proposed_name\" (short task title, required), \"proposed_description\" (one paragraph scope, \
required), optionally \"proposed_effort\" (one of: trivial, small, medium, large, max), \
optionally \"proposed_work_kind\" (one of: task, chore, project), optionally \"rationale\" \
(why worth doing). If there are no concrete follow-on items, return an empty array [].\n\
\n\
Transcript tail:\n\
---\n\
{transcript_tail}\n\
---"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_manifest_path_swaps_extension() {
        assert_eq!(
            sibling_manifest_path("tools/boss/docs/designs/attentions.md").as_deref(),
            Some("tools/boss/docs/designs/attentions.attentions.json")
        );
        assert_eq!(
            sibling_manifest_path("docs/x.markdown").as_deref(),
            Some("docs/x.attentions.json")
        );
        assert_eq!(sibling_manifest_path("docs/x.txt"), None);
    }

    #[test]
    fn parses_owner_repo_from_pr_url() {
        assert_eq!(
            parse_owner_repo_from_pr_url("https://github.com/spinyfin/mono/pull/991"),
            Some(("spinyfin".to_owned(), "mono".to_owned()))
        );
        assert_eq!(parse_owner_repo_from_pr_url("not a url"), None);
    }

    #[test]
    fn parses_question_manifest() {
        let raw = r#"[
            {"question_type": "yes_no", "prompt": "Gate behind a flag?", "anchor": "rollout"},
            {"question_type": "multiple_choice", "prompt": "How many tables?",
             "choices": ["one", "two"], "anchor": "schema"}
        ]"#;
        let entries = parse_question_manifest(raw).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].question_type, "yes_no");
        assert_eq!(entries[1].choices.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn build_question_input_rejects_bad_entries() {
        let bad_type = QuestionManifestEntry {
            question_type: "essay".to_owned(),
            prompt: "?".to_owned(),
            choices: None,
            anchor: None,
        };
        assert!(build_question_input(&bad_type, "P", "T", "d.md", "r", "b").is_none());

        let mc_no_choices = QuestionManifestEntry {
            question_type: "multiple_choice".to_owned(),
            prompt: "?".to_owned(),
            choices: None,
            anchor: None,
        };
        assert!(build_question_input(&mc_no_choices, "P", "T", "d.md", "r", "b").is_none());

        let empty_prompt = QuestionManifestEntry {
            question_type: "prompt".to_owned(),
            prompt: "   ".to_owned(),
            choices: None,
            anchor: None,
        };
        assert!(build_question_input(&empty_prompt, "P", "T", "d.md", "r", "b").is_none());
    }

    #[test]
    fn build_question_input_serializes_choices() {
        let mc = QuestionManifestEntry {
            question_type: "multiple_choice".to_owned(),
            prompt: "pick".to_owned(),
            choices: Some(vec!["a".to_owned(), "b".to_owned()]),
            anchor: Some("sec".to_owned()),
        };
        let input = build_question_input(&mc, "P", "T", "d.md", "r", "b").unwrap();
        assert_eq!(input.choice_options.as_deref(), Some(r#"["a","b"]"#));
        assert_eq!(input.source_anchor.as_deref(), Some("sec"));
    }

    #[test]
    fn followups_fallback_handles_fenced_json() {
        let text = "Some summary.\n\nFOLLOWUPS:\n```json\n[\n  {\"proposed_name\": \"Wire retries\", \"proposed_description\": \"add backoff\", \"proposed_effort\": \"small\"}\n]\n```\n";
        let entries = followups_from_driver_fallback(&crate::driver::ClaudeDriver, text, "e1");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].proposed_name, "Wire retries");
        assert_eq!(entries[0].proposed_effort.as_deref(), Some("small"));
    }

    #[test]
    fn followups_fallback_handles_unfenced_array() {
        let text = "FOLLOWUPS: [{\"proposed_name\": \"X\", \"proposed_description\": \"y\"}]";
        let entries = followups_from_driver_fallback(&crate::driver::ClaudeDriver, text, "e1");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].proposed_name, "X");
    }

    #[test]
    fn followups_fallback_uses_last_sentinel() {
        // An earlier mention (e.g. echoing instructions) is ignored in favour
        // of the final, real block.
        let text = "I will emit FOLLOWUPS: later.\n\nFOLLOWUPS:\n[{\"proposed_name\": \"Real\", \"proposed_description\": \"d\"}]";
        let entries = followups_from_driver_fallback(&crate::driver::ClaudeDriver, text, "e1");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].proposed_name, "Real");
    }

    #[test]
    fn followups_fallback_empty_without_sentinel() {
        assert!(followups_from_driver_fallback(&crate::driver::ClaudeDriver, "no block here [1,2,3]", "e1").is_empty());
    }

    /// `followups_from_driver_fallback` must dispatch to whichever driver it
    /// is given, not a hardcoded `ClaudeDriver`: Codex declares no
    /// FOLLOWUPS-block convention (`structured_output_fallback` always
    /// returns `Vec::new()`), so the exact text that parses under Claude's
    /// convention must yield nothing under Codex's.
    #[test]
    fn followups_fallback_is_empty_for_a_driver_with_no_convention() {
        let text = "Some summary.\n\nFOLLOWUPS:\n```json\n[{\"proposed_name\": \"Wire retries\", \"proposed_description\": \"add backoff\"}]\n```\n";
        assert!(!followups_from_driver_fallback(&crate::driver::ClaudeDriver, text, "e1").is_empty());
        assert!(
            followups_from_driver_fallback(&crate::driver::CodexDriver::default(), text, "e1").is_empty(),
            "Codex declares no FOLLOWUPS convention; this must not silently reuse Claude's parser",
        );
    }

    #[test]
    fn read_followups_artifact_parses_valid_array_and_skips_malformed() {
        let dir = std::env::temp_dir().join(format!("boss-fu-art-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Absent artifact → None (the normal "no followups" case).
        assert!(read_followups_artifact(Some(&dir), "missing").is_none());

        // Valid FollowupEntry array → Some.
        std::fs::write(
            crate::structured_output::path_for(&dir, "e1", StructuredOutputKind::Followups),
            r#"[{"proposed_name":"Wire retries","proposed_description":"add backoff"}]"#,
        )
        .unwrap();
        let entries = read_followups_artifact(Some(&dir), "e1").expect("valid array parses");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].proposed_name, "Wire retries");

        // Explicit empty array → Some(empty) (deliberately "no followups",
        // distinct from absent — the caller must not fall back to transcript).
        std::fs::write(
            crate::structured_output::path_for(&dir, "e3", StructuredOutputKind::Followups),
            "[]",
        )
        .unwrap();
        assert_eq!(read_followups_artifact(Some(&dir), "e3").map(|v| v.len()), Some(0));

        // Malformed → None (caller falls back to the transcript sentinel).
        std::fs::write(
            crate::structured_output::path_for(&dir, "e2", StructuredOutputKind::Followups),
            "{not json}",
        )
        .unwrap();
        assert!(read_followups_artifact(Some(&dir), "e2").is_none());

        // No dir provided → None.
        assert!(read_followups_artifact(None, "e1").is_none());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn build_followup_input_drops_unknown_work_kind() {
        let entry = FollowupEntry {
            proposed_name: "Do X".to_owned(),
            proposed_description: Some("desc".to_owned()),
            proposed_effort: None,
            proposed_work_kind: Some("epic".to_owned()),
            rationale: None,
        };
        let input = build_followup_input(&entry, "T1", "E1").unwrap();
        assert_eq!(input.proposed_work_kind, None);
        assert_eq!(input.proposed_name.as_deref(), Some("Do X"));

        let nameless = FollowupEntry {
            proposed_name: "  ".to_owned(),
            proposed_description: None,
            proposed_effort: None,
            proposed_work_kind: None,
            rationale: None,
        };
        assert!(build_followup_input(&nameless, "T1", "E1").is_none());
    }

    // ── Backstop helper tests ────────────────────────────────────────────────

    #[test]
    fn is_risks_heading_matches_variants() {
        assert!(is_risks_heading("risks / open questions"));
        assert!(is_risks_heading("risks/open questions"));
        assert!(is_risks_heading("open questions"));
        assert!(is_risks_heading("open question"));
        assert!(is_risks_heading("risks and open questions"));
        assert!(is_risks_heading("risks"));
        assert!(is_risks_heading("open questions and risks"));
    }

    #[test]
    fn is_risks_heading_rejects_unrelated() {
        assert!(!is_risks_heading("introduction"));
        assert!(!is_risks_heading("implementation"));
        assert!(!is_risks_heading("alternatives considered"));
        assert!(!is_risks_heading("chosen approach"));
    }

    #[test]
    fn extract_risks_section_numbered_list() {
        let doc = "# Intro\n\nSome text.\n\n## Risks / open questions\n\n\
                   1. **OQ1** — First question text.\n\
                   2. **OQ2** — Second question text.\n\n\
                   ## Next section\n\nOther content.";
        let items = extract_risks_section_items(doc);
        assert_eq!(items.len(), 2);
        assert!(items[0].contains("First question text"), "got: {}", items[0]);
        assert!(items[1].contains("Second question text"), "got: {}", items[1]);
        // Bold markers should be stripped.
        assert!(!items[0].contains("**"), "bold not stripped: {}", items[0]);
    }

    #[test]
    fn extract_risks_section_bulleted_list() {
        let doc = "# Doc\n\n## Open Questions\n\n\
                   - Should we gate behind a flag?\n\
                   * What is the table count?\n\
                   + Another one.\n\n\
                   ## Done\n";
        let items = extract_risks_section_items(doc);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], "Should we gate behind a flag?");
        assert_eq!(items[1], "What is the table count?");
        assert_eq!(items[2], "Another one.");
    }

    #[test]
    fn extract_risks_section_no_match_returns_empty() {
        let doc = "# Intro\n\nNothing relevant here.\n\n## Implementation\n\nCode.";
        assert!(extract_risks_section_items(doc).is_empty());
    }

    #[test]
    fn extract_risks_section_stops_at_next_heading() {
        let doc = "## Risks / open questions\n\n1. Only this.\n\n## Next\n\n1. Not this.";
        let items = extract_risks_section_items(doc);
        assert_eq!(items.len(), 1);
        assert!(items[0].contains("Only this"));
    }

    #[test]
    fn strip_numbered_list_prefix_handles_variants() {
        assert_eq!(strip_numbered_list_prefix("1. text"), Some("text"));
        assert_eq!(strip_numbered_list_prefix("12. text"), Some("text"));
        assert_eq!(strip_numbered_list_prefix("3) text"), Some("text"));
        assert_eq!(strip_numbered_list_prefix("not a list"), None);
        assert_eq!(strip_numbered_list_prefix("1 text"), None);
    }

    #[test]
    fn strip_markdown_bold_removes_markers() {
        assert_eq!(strip_markdown_bold("**bold** text"), "bold text");
        assert_eq!(strip_markdown_bold("__also bold__"), "also bold");
        assert_eq!(strip_markdown_bold("plain text"), "plain text");
        assert_eq!(strip_markdown_bold("**OQ1** — First."), "OQ1 — First.");
    }

    #[test]
    fn build_followups_supervisor_prompt_contains_tail() {
        let tail = "some transcript content here";
        let prompt = build_followups_supervisor_prompt(tail);
        assert!(prompt.contains(tail));
        assert!(prompt.contains("JSON array"));
        assert!(prompt.contains("proposed_name"));
    }

    #[tokio::test]
    async fn reconcile_task_followups_uses_recorded_launch_stamp_over_live_policy() {
        let (_dir, db) = crate::test_support::open_db();
        let product = crate::test_support::create_test_product(&db);
        let chore = crate::test_support::create_test_chore(&db, &product.id, "stamped followup");
        db.update_work_item(
            &chore.id,
            crate::work::WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = crate::test_support::create_ready_chore_execution(&db, &chore.id);
        db.start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "ws-1", "/tmp/ws-1")
            .unwrap();
        db.record_execution_launch_config(&execution.id, "claude", "claude-sonnet-4-6", None)
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let canonical_path = dir.path().join("claude-canonical.jsonl");
        std::fs::write(
            &canonical_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "assistant",
                    "message": {
                        "content": [{
                            "type": "text",
                            "text": "Done.\n\nFOLLOWUPS:\n[{\"proposed_name\": \"Wire stamped followup\", \"proposed_description\": \"keep recorded driver\"}]"
                        }]
                    }
                })
            ),
        )
        .unwrap();

        // Live policy is `codex` (whose `structured_output_fallback(Followups)`
        // returns empty); the recorded `claude` launch stamp must win and
        // recover the followup from canonical prose.
        let live = crate::driver_transcript::driver_for_execution(&db, &execution.id).unwrap();
        assert_eq!(live.descriptor().name, "codex");

        let (_, members) = reconcile_task_followups(&db, &chore.id, &execution.id, None, canonical_path.to_str())
            .await
            .expect("recorded claude stamp must recover followup despite live codex policy");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].proposed_name.as_deref(), Some("Wire stamped followup"));

        // Guard-only `kiro` stamp beats live `claude` policy: Kiro declares no
        // prose followup fallback, whereas live `claude` would scrape the block.
        let guard_chore = crate::test_support::create_test_chore(&db, &product.id, "guard followup");
        let guard_exec = crate::test_support::create_ready_chore_execution(&db, &guard_chore.id);
        db.start_execution_run(&guard_exec.id, "review-1", "mono", "lease-2", "ws-2", "/tmp/ws-2")
            .unwrap();
        db.record_execution_launch_config(&guard_exec.id, "kiro", "claude-sonnet-5.5", None)
            .unwrap();
        let guard_live = crate::driver_transcript::driver_for_execution(&db, &guard_exec.id).unwrap();
        assert_eq!(guard_live.descriptor().name, "claude");
        assert!(
            reconcile_task_followups(&db, &guard_chore.id, &guard_exec.id, None, canonical_path.to_str())
                .await
                .is_none(),
            "guard-only kiro stamp must not fall back to live claude prose scraping",
        );

        // Unregistered stamp refuses live `codex` normalization on a Codex rollout.
        let codex_path = dir.path().join("codex-rollout.jsonl");
        std::fs::write(
            &codex_path,
            format!(
                "{}\n{}\n",
                serde_json::json!({"timestamp": "2026-07-27T00:00:00Z", "type": "session_meta", "payload": {"id": "s1"}}),
                serde_json::json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": "FOLLOWUPS:\n[{\"proposed_name\": \"Must not parse\", \"proposed_description\": \"unknown stamp\"}]"
                        }]
                    }
                })
            ),
        )
        .unwrap();
        let bad_exec = crate::test_support::create_ready_chore_execution(&db, &chore.id);
        db.record_execution_launch_config(&bad_exec.id, "not-a-registered-driver", "gpt-5.5-codex", None)
            .unwrap();
        assert!(
            reconcile_task_followups(&db, &chore.id, &bad_exec.id, None, codex_path.to_str())
                .await
                .is_none(),
            "unregistered stamp must not fall back to live codex policy",
        );
    }
}
