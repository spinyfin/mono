//! Structured-first creation pipeline for Attentions
//! (design: `tools/boss/docs/designs/attentions.md`, "Creation pipeline").
//!
//! Two structured producers feed the engine-owned store
//! ([`WorkDb::reconcile_attentions`]):
//!
//! - **Questions** — a design worker sends questions with
//!   `boss propose design-question`. [`reconcile_design_doc_questions`] also
//!   reads a sibling `<slug>.attentions.json` from already-open design PRs,
//!   sharing the same group identity and `content_key` so a PR with both does
//!   not double-ask. Open members are withdrawn only from a successful
//!   snapshot.
//! - **Followups** — an implementation worker proposes follow-ups with
//!   `boss propose followup-task`, which upserts a `followup|{task_id}`
//!   group synchronously. At completion, [`reconcile_task_followups`] also
//!   reads the engine-owned structured-output artifact (see
//!   [`crate::structured_output`]) as a counted fallback when
//!   `followup_proposals_seam` is on. Worker transcripts are not scanned.
//!
//! Both paths are content-idempotent: re-detecting the same PR or
//! re-emitting the same block never appends duplicate members (the dedup
//! lives in [`WorkDb::reconcile_attentions`]). Docs without a sibling
//! manifest do not synthesize questions from prose.

use std::path::Path;

use boss_protocol::{Attention, AttentionGroup, CreateAttentionInput};
use serde::Deserialize;

use crate::design_detector;
use crate::structured_output::StructuredOutputKind;
use crate::work::WorkDb;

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

/// One entry of a follow-ups structured-output artifact.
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

#[derive(Debug)]
enum ManifestLoad {
    Found {
        inputs: Vec<CreateAttentionInput>,
        complete: bool,
    },
    Absent,
    Failed,
}

/// Fired from `completion::finalize_pr_transition` for a design or a
/// revision of a design. Withdraws open members using only positive
/// evidence from this execution (a successfully read manifest and/or its
/// design-question proposals), then upserts the manifest entries still on
/// already-open PRs. Missing and failed manifest reads leave existing
/// questions untouched.
pub async fn reconcile_design_doc_questions(
    work_db: &WorkDb,
    task_id: &str,
    execution_id: &str,
    project_id: &str,
    pr_url: &str,
    merged: bool,
) -> Option<(AttentionGroup, Vec<Attention>)> {
    let source_task_id = if work_db.design_question_cards_enabled().unwrap_or(true) {
        work_db.design_question_source_task_id(task_id).ok().flatten()?
    } else {
        task_id.to_owned()
    };
    let allow_doc_only_manifest_pairing = work_db.doc_only_manifest_pairing_enabled().unwrap_or(true);
    let load = load_design_question_manifest(
        task_id,
        &source_task_id,
        project_id,
        pr_url,
        merged,
        allow_doc_only_manifest_pairing,
    )
    .await;
    let inputs = match load {
        ManifestLoad::Found { inputs, complete } => {
            let manifest = complete.then_some(inputs.as_slice());
            if let Err(err) = work_db.withdraw_dropped_design_questions(task_id, execution_id, manifest) {
                tracing::warn!(
                    task_id,
                    ?err,
                    "attentions detector: failed to withdraw dropped design questions"
                );
            }
            inputs
        }
        ManifestLoad::Absent | ManifestLoad::Failed => {
            if let Err(err) = work_db.withdraw_dropped_design_questions(task_id, execution_id, None) {
                tracing::warn!(
                    task_id,
                    ?err,
                    "attentions detector: failed to preserve design questions"
                );
            }
            Vec::new()
        }
    };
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

#[derive(Debug)]
enum ManifestFetch {
    Found {
        raw: String,
        branch: String,
        /// True only when the content came from the authoritative branch for
        /// this PR state (head for open, base for merged) with no prior read
        /// errors. Fallback reads remain additive and cannot withdraw open
        /// questions.
        authoritative: bool,
    },
    Absent,
    Failed,
}

async fn fetch_manifest_from_branches<F, Fut>(
    task_id: &str,
    manifest_path: &str,
    head_ref_name: Option<&str>,
    base_ref_name: Option<&str>,
    merged: bool,
    mut fetch: F,
) -> ManifestFetch
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<String>>>,
{
    // Prefer the head branch while the PR is open (the doc lives there);
    // prefer the base branch once merged (the head may be deleted). Try both
    // so a fast create-and-merge still resolves, but only the primary branch
    // without prior errors can authorize withdrawals.
    let (primary, secondary) = if merged {
        (base_ref_name, head_ref_name)
    } else {
        (head_ref_name, base_ref_name)
    };
    let primary = primary.map(str::trim).filter(|b| !b.is_empty());
    let mut branches: Vec<String> = Vec::new();
    for b in [primary, secondary.map(str::trim)].into_iter().flatten() {
        if !b.is_empty() && !branches.iter().any(|existing| existing == b) {
            branches.push(b.to_owned());
        }
    }

    let mut saw_error = false;
    for branch in branches {
        match fetch(branch.clone()).await {
            Ok(Some(raw)) => {
                let authoritative = !saw_error && primary == Some(branch.as_str());
                return ManifestFetch::Found {
                    raw,
                    branch,
                    authoritative,
                };
            }
            Ok(None) => {}
            Err(err) => {
                saw_error = true;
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
    if saw_error {
        ManifestFetch::Failed
    } else {
        ManifestFetch::Absent
    }
}

async fn load_design_question_manifest(
    task_id: &str,
    source_task_id: &str,
    project_id: &str,
    pr_url: &str,
    merged: bool,
    allow_doc_only_manifest_pairing: bool,
) -> ManifestLoad {
    let Some(scan) = design_detector::scan_pr(task_id, pr_url, allow_doc_only_manifest_pairing).await else {
        return ManifestLoad::Failed;
    };
    let Some(doc_path) = scan.doc_path else {
        return ManifestLoad::Absent;
    };
    let Some(manifest_path) = sibling_manifest_path(&doc_path) else {
        return ManifestLoad::Absent;
    };
    let Some((owner, repo)) = parse_owner_repo_from_pr_url(pr_url) else {
        tracing::warn!(
            task_id,
            pr_url,
            "attentions detector: cannot parse owner/repo from PR URL; skipping question manifest"
        );
        return ManifestLoad::Failed;
    };

    let (raw, branch, authoritative) = match fetch_manifest_from_branches(
        task_id,
        &manifest_path,
        scan.head_ref_name.as_deref(),
        scan.base_ref_name.as_deref(),
        merged,
        |branch| {
            let owner = owner.clone();
            let repo = repo.clone();
            let manifest_path = manifest_path.clone();
            async move { boss_github::contents::fetch_repo_file(&owner, &repo, &manifest_path, &branch).await }
        },
    )
    .await
    {
        ManifestFetch::Found {
            raw,
            branch,
            authoritative,
        } => (raw, branch, authoritative),
        ManifestFetch::Absent => return ManifestLoad::Absent,
        ManifestFetch::Failed => return ManifestLoad::Failed,
    };

    let entries = match parse_question_manifest(&raw) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(
                task_id,
                manifest_path,
                ?err,
                "attentions detector: question manifest is not valid JSON; skipping"
            );
            return ManifestLoad::Failed;
        }
    };

    let repo_remote_url = format!("https://github.com/{owner}/{repo}");
    let mut complete = authoritative;
    let inputs: Vec<CreateAttentionInput> = entries
        .iter()
        .filter_map(|entry| {
            let input = build_question_input(entry, project_id, source_task_id, &doc_path, &repo_remote_url, &branch);
            if input.is_none() {
                complete = false;
            }
            input
        })
        .collect();
    ManifestLoad::Found { inputs, complete }
}

/// Build a `question` [`CreateAttentionInput`] from a manifest entry, or
/// `None` when the entry is malformed (unknown `question_type`, empty prompt,
/// or a `multiple_choice` with no choices). `source_task_id` is the design
/// chain's stable root so a pointer change cannot fork the group.
fn build_question_input(
    entry: &QuestionManifestEntry,
    project_id: &str,
    source_task_id: &str,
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
            .source_task_id(source_task_id)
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

// ── Followups: structured-output artifact ───────────────────────────────────

/// Fired from `completion::finalize_pr_transition` for any completing work
/// item. Reads followups from the engine-owned structured-output artifact —
/// schema-validated as a `FollowupEntry` JSON array — and upserts a
/// `followup|{work_item_id}` group. Returns the group + newly-inserted
/// members, or `None` when there is no artifact or no new followups.
///
/// Followups are **optional**: an absent artifact means "no followups" (the
/// normal case), and a *malformed* artifact is logged and treated as none —
/// never a re-prompt. This reconcile must never mask the surrounding PR
/// transition. All failures are logged and swallowed.
///
/// `boss propose followup-task` already upserts members into the `followup`
/// attention group synchronously at submission time
/// (`crate::work::proposal_apply::stage_followup_task_in_transaction`). This
/// artifact read is a counted fallback for entries a proposal did not
/// already cover. Worker transcripts are not scanned.
pub async fn reconcile_task_followups(
    work_db: &WorkDb,
    work_item_id: &str,
    execution_id: &str,
    structured_output_dir: Option<&Path>,
) -> Option<(AttentionGroup, Vec<Attention>)> {
    let entries = read_followups_artifact(structured_output_dir, execution_id)?;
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
/// A *malformed* artifact is logged at WARN and yields `None` — followups
/// are optional and best effort, so a bad manifest must never block the PR
/// transition or trigger a re-prompt. An explicit empty array (`[]`) parses
/// to `Some(vec![])`, which the caller treats as "no followups". Worker
/// transcripts are not scanned.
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
                 FollowupEntry JSON array; ignoring"
            );
            None
        }
    }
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
        // distinct from absent).
        std::fs::write(
            crate::structured_output::path_for(&dir, "e3", StructuredOutputKind::Followups),
            "[]",
        )
        .unwrap();
        assert_eq!(read_followups_artifact(Some(&dir), "e3").map(|v| v.len()), Some(0));

        // Malformed → None (no transcript fallback).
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

    #[tokio::test]
    async fn base_fallback_after_failed_or_absent_head_cannot_withdraw_questions() {
        let manifest_on_base = r#"[{"question_type":"yes_no","prompt":"Old base question?","anchor":"old"}]"#;
        let head_manifest = r#"[{"question_type":"yes_no","prompt":"Head-only question?","anchor":"new"}]"#;

        // Head errors, base has an older manifest -> additive only (authoritative = false).
        let fetched = fetch_manifest_from_branches(
            "t1",
            "docs/designs/foo.attentions.json",
            Some("feat"),
            Some("main"),
            false,
            |branch| async move {
                if branch == "feat" {
                    anyhow::bail!("transient github error")
                } else {
                    Ok(Some(manifest_on_base.to_owned()))
                }
            },
        )
        .await;
        match fetched {
            ManifestFetch::Found {
                branch, authoritative, ..
            } => {
                assert_eq!(branch, "main");
                assert!(!authoritative, "base fallback after head error must not withdraw");
            }
            other => panic!("expected fallback Found, got {other:?}"),
        }

        // Head file absent, base has an older manifest -> additive only (authoritative = false).
        let fetched = fetch_manifest_from_branches(
            "t1",
            "docs/designs/foo.attentions.json",
            Some("feat"),
            Some("main"),
            false,
            |branch| async move {
                if branch == "feat" {
                    Ok(None)
                } else {
                    Ok(Some(manifest_on_base.to_owned()))
                }
            },
        )
        .await;
        match fetched {
            ManifestFetch::Found {
                branch, authoritative, ..
            } => {
                assert_eq!(branch, "main");
                assert!(!authoritative, "base fallback after absent head must not withdraw");
            }
            other => panic!("expected fallback Found, got {other:?}"),
        }

        // Head manifest present with no error -> authoritative = true.
        let fetched = fetch_manifest_from_branches(
            "t1",
            "docs/designs/foo.attentions.json",
            Some("feat"),
            Some("main"),
            false,
            |branch| async move {
                if branch == "feat" {
                    Ok(Some(head_manifest.to_owned()))
                } else {
                    Ok(Some(manifest_on_base.to_owned()))
                }
            },
        )
        .await;
        match fetched {
            ManifestFetch::Found {
                branch, authoritative, ..
            } => {
                assert_eq!(branch, "feat");
                assert!(authoritative);
            }
            other => panic!("expected authoritative Found, got {other:?}"),
        }
    }
}
