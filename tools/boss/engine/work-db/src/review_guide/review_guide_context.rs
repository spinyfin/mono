//! Orientation inputs for a review guide: the originating task, the
//! revisions filed against its PR, and the containing project.
//!
//! A guide covers a whole PR, and every revision shares its chain root's PR
//! (see [`chain_root`]), so the originating task is always the chain root.
//! Everything here is required context rather than best-effort: when the
//! root, a revision, or the project cannot be loaded this returns an error
//! naming what was missing, so the guide run fails visibly instead of
//! producing a guide with no orientation.

use std::collections::{HashMap, HashSet};

use boss_review_guide::{
    GuideContext, OriginMergedPr, PostMergeReviewFinding, PostMergeReviewFollowup, PostMergeReviewReport, RelatedWork,
    Relation, Revision, RevisionOrigin, RootTask,
};

use crate::*;

#[path = "review_guide_push_references.rs"]
mod push_references;

/// Project pieces listed to the guide. A project with more pieces than this
/// keeps the declared dependencies first and truncates the unrelated rest.
const MAX_RELATED_WORK: usize = 40;

/// Classify a revision by the provenance stamped on it at creation, using
/// the same classifier the dispatcher uses so the two cannot drift. Anything
/// the engine did not mint for review findings, a CI failure, or a merge
/// conflict was asked for by a person (a guide comment, a PR comment, the
/// CLI, the app).
fn revision_origin(created_via: &str) -> RevisionOrigin {
    match DispatchClass::classify(Some(TaskKind::Revision.as_str()), Some(created_via)) {
        DispatchClass::PrReviewRevision => RevisionOrigin::ReviewFindings,
        DispatchClass::CiFixRevision => RevisionOrigin::CiFix,
        DispatchClass::MergeConflictRevision => RevisionOrigin::MergeConflict,
        DispatchClass::OtherRevision | DispatchClass::OtherWork => RevisionOrigin::HumanRequested,
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The "registered screenshots" block of a guide prompt: a JSON manifest of
    /// the review metadata for every screenshot on the task chain (revisions
    /// included), or a sentence saying there are none. Never local paths or
    /// evidence URLs, and JSON quoting keeps a multiline caption from creating
    /// headings. Shared by the agent-session prompt and the single-call prompt.
    pub fn review_guide_screenshot_manifest(&self, root_task_id: &str) -> Result<String> {
        let attachments = self.list_work_attachments_for_chain(root_task_id)?;
        if attachments.is_empty() {
            return Ok("No screenshots are registered for this task or its revisions.\n".to_owned());
        }
        let manifest: Vec<_> = attachments
            .iter()
            .map(|attachment| {
                serde_json::json!({
                    "id": attachment.id,
                    "caption": attachment.caption,
                    "pixel_width": attachment.pixel_width,
                    "pixel_height": attachment.pixel_height,
                    "image_available": !attachment.is_reclaimed(),
                })
            })
            .collect();
        Ok(format!(
            "Screenshots registered for this task and its revisions:\n\n{}\n",
            serde_json::to_string_pretty(&manifest)?
        ))
    }

    /// Gather the orientation inputs for the guide on `root_task_id`'s PR,
    /// pinned at `head_sha`. Errors when the root, the project it names, or
    /// any revision row cannot be read.
    pub fn review_guide_task_context(&self, root_task_id: &str, pr_url: &str, head_sha: &str) -> Result<GuideContext> {
        self.review_guide_task_context_for_launch(root_task_id, pr_url, head_sha, false)
    }

    /// Gather context using the arm chosen for this launch, never live flags.
    pub fn review_guide_task_context_for_launch(
        &self,
        root_task_id: &str,
        pr_url: &str,
        head_sha: &str,
        slim: bool,
    ) -> Result<GuideContext> {
        let conn = self.connect()?;
        let root = query_task(&conn, root_task_id)
            .with_context(|| format!("loading the originating task {root_task_id} for its review guide"))?
            .with_context(|| {
                format!("review guide orientation needs the originating task, but task {root_task_id} does not exist")
            })?;

        let source_automation = root
            .source_automation_id
            .as_deref()
            .map(|id| {
                automations::query_automation(&conn, id).map(|automation| match automation {
                    Some(automation) => boss_review_guide::SourceAutomation::Present {
                        label: automation.short_id.map(|id| format!("A{id}")).unwrap_or(automation.id),
                        name: automation.name,
                        standing_instruction: automation.standing_instruction,
                    },
                    None => boss_review_guide::SourceAutomation::Deleted,
                })
            })
            .transpose()
            .context("loading the creating automation for the review guide")?;

        let head_revision: Option<String> = conn
            .query_row(
                "SELECT revision_task_id FROM pr_review_guide_revision_heads
                 WHERE root_task_id = ?1 AND pr_url = ?2 AND head_sha = ?3",
                params![root_task_id, pr_url, head_sha],
                |row| row.get(0),
            )
            .optional()
            .with_context(|| format!("loading the revision that produced head {head_sha}"))?;

        // Revisions that pushed commits for this PR, whatever their status
        // now: their commits are in the pinned head even if the revision was
        // later parked or archived.
        let pushed_revisions: HashSet<String> = {
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT revision_task_id FROM pr_review_guide_revision_heads
                     WHERE root_task_id = ?1 AND pr_url = ?2",
                )
                .context("preparing the pushed-revision lookup")?;
            stmt.query_map(params![root_task_id, pr_url], |row| row.get(0))
                .context("loading the revisions that pushed to this PR")?
                .collect::<rusqlite::Result<_>>()
                .context("reading the revisions that pushed to this PR")?
        };

        // Optional detail that only the concise format renders, so a failure
        // here must not stop a guide of either format.
        let push_references = push_references::load(&conn, root_task_id, pr_url, head_sha, &root.name, |comparison| {
            let capture = self.pr_review_guide_comparison_on(&conn, comparison).ok().flatten();
            let commits = capture.and_then(|capture| capture.packet.commits).unwrap_or_default();
            commits.into_iter().map(|commit| commit.sha).collect()
        })
        .unwrap_or_else(|error| {
            tracing::warn!(root_task_id, ?error, "review guide: could not load the push boundaries");
            Vec::new()
        });

        let mut revisions = Vec::new();
        for id in collect_chain_revision_ids(&conn, root_task_id)? {
            let task = query_task(&conn, &id)
                .with_context(|| format!("loading revision {id} for the review guide of task {root_task_id}"))?
                .with_context(|| {
                    format!("revision {id} of task {root_task_id} disappeared while loading its guide context")
                })?;
            // A revision that has not started, is parked, or was archived has
            // not changed the PR unless it recorded a head; listing it would
            // invite the guide to credit it with changes it never made.
            if !pushed_revisions.contains(&id)
                && matches!(
                    task.status,
                    TaskStatus::Todo | TaskStatus::Blocked | TaskStatus::Archived
                )
            {
                continue;
            }
            revisions.push((
                task.created_at.clone(),
                Revision::builder()
                    .origin(revision_origin(&task.created_via))
                    .name(task.name)
                    .description(context_description(task.description, slim))
                    .status(task.status.as_str())
                    .produced_pinned_head(head_revision.as_deref() == Some(id.as_str()))
                    .build(),
            ));
        }
        revisions.sort_by(|a, b| a.0.cmp(&b.0));

        let file_count_allowance = file_count_allowance::latest_for_work_item(&conn, root_task_id)
            .with_context(|| format!("loading file-count allowance for {root_task_id}"))?
            .map(|allowance| allowance.summary);

        let mut project = match root.project_id.as_deref() {
            Some(project_id) => Some(self.project_context(&conn, project_id, root_task_id, slim)?),
            None => None,
        };
        // Resolving the design document and post-merge follow-up context
        // connect again; release this connection first or the pool deadlocks
        // against itself.
        drop(conn);
        if let (Some(project), Some(project_id)) = (project.as_mut(), root.project_id.as_deref()) {
            project.design_doc = self.design_doc_reference(project_id)?;
        }
        let post_merge_review_followup = self.post_merge_followup_context(&root)?;

        Ok(GuideContext::builder()
            .push_references(push_references)
            .slim_project(slim)
            .maybe_source_automation(source_automation)
            .root(
                RootTask::builder()
                    .name(root.name)
                    .description(context_description(root.description, slim))
                    .build(),
            )
            .revisions(revisions.into_iter().map(|(_, revision)| revision).collect())
            .maybe_project(project)
            .maybe_post_merge_review_followup(post_merge_review_followup)
            .maybe_file_count_allowance(file_count_allowance)
            .build())
    }

    fn project_context(
        &self,
        conn: &Connection,
        project_id: &str,
        root_task_id: &str,
        slim: bool,
    ) -> Result<boss_review_guide::Project> {
        let project = query_project(conn, project_id)
            .with_context(|| format!("loading project {project_id} for the review guide of task {root_task_id}"))?
            .with_context(|| {
                format!(
                    "review guide orientation needs the containing project, but project {project_id} named by task {root_task_id} does not exist"
                )
            })?;

        // Declared dependencies say which pieces came before and after.
        let mut related: Vec<RelatedWork> = Vec::new();
        let mut related_ids = HashSet::new();
        for (relation, sql) in [
            (
                Relation::BuildsOn,
                "SELECT DISTINCT t.name, t.status, t.id FROM work_item_dependencies d
                 JOIN tasks t ON t.id = d.prerequisite_id
                 WHERE d.dependent_id = ?1 AND (d.relation = 'blocks' OR (?2 AND d.relation = 'merge_order')) AND t.deleted_at IS NULL
                   AND (NOT ?2 OR t.project_id = ?3)
                 ORDER BY t.created_at",
            ),
            (
                Relation::Enables,
                "SELECT DISTINCT t.name, t.status, t.id FROM work_item_dependencies d
                 JOIN tasks t ON t.id = d.dependent_id
                 WHERE d.prerequisite_id = ?1 AND (d.relation = 'blocks' OR (?2 AND d.relation = 'merge_order')) AND t.deleted_at IS NULL
                   AND (NOT ?2 OR t.project_id = ?3)
                 ORDER BY t.created_at",
            ),
        ] {
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(params![root_task_id, slim, project_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (name, status, id) =
                    row.with_context(|| format!("loading project work related to {root_task_id}"))?;
                related_ids.insert(id);
                related.push(
                    RelatedWork::builder()
                        .name(name)
                        .relation(relation)
                        .status(status)
                        .build(),
                );
            }
        }
        let mut stmt = conn.prepare(
            "SELECT name, status, id FROM tasks
             WHERE project_id = ?1 AND id <> ?2 AND deleted_at IS NULL
               AND (?3 OR (kind NOT IN ('revision', 'design_postmortem') AND status <> 'archived'))
             ORDER BY COALESCE(ordinal, 0), created_at",
        )?;
        let rows = stmt.query_map(params![project_id, root_task_id, slim], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (name, status, id) = row.with_context(|| format!("loading the tasks of project {project_id}"))?;
            if if slim {
                !related_ids.contains(&id)
            } else {
                !related.iter().any(|work| work.name == name)
            } {
                related.push(
                    RelatedWork::builder()
                        .name(name)
                        .relation(Relation::Related)
                        .status(status)
                        .build(),
                );
            }
        }
        if !slim {
            related.truncate(MAX_RELATED_WORK);
        }

        Ok(boss_review_guide::Project::builder()
            .id(project_id)
            .name(project.name)
            .goal(project.goal)
            .description(context_description(project.description, slim))
            .related_work(related)
            .build())
    }

    /// Compact context for a project-scoped implementation task, including both
    /// directions of declared dependencies and the full sibling census.
    pub fn slim_project_prompt_context(&self, project_id: &str, task_id: &str) -> Result<String> {
        let conn = self.connect()?;
        let mut project = self.project_context(&conn, project_id, task_id, true)?;
        drop(conn);
        project.design_doc = self.design_doc_reference(project_id)?;
        Ok(boss_review_guide::render_slim_project(&project))
    }

    /// The design document as a sentence the guide worker can act on. A
    /// pointer that is set but cannot be resolved is reported as such rather
    /// than hidden: the worker should know a document exists.
    fn design_doc_reference(&self, project_id: &str) -> Result<Option<String>> {
        let resolved = self
            .resolve_project_design_doc(project_id, |_| None)
            .with_context(|| format!("resolving the design document of project {project_id}"))?;
        Ok(match resolved.state {
            ProjectDesignDocState::NotSet => None,
            ProjectDesignDocState::Resolved { resolved, web_url, .. } => Some(format!(
                "`{}` on branch `{}` in `{}` ({web_url}); read it from the checkout when the path exists there",
                resolved.path, resolved.branch, resolved.repo_remote_url
            )),
            ProjectDesignDocState::Broken { reason } => Some(format!(
                "a design document is recorded but cannot be located ({reason})"
            )),
        })
    }

    fn post_merge_followup_context(&self, root: &Task) -> Result<Option<PostMergeReviewFollowup>> {
        let conn = self.connect()?;
        let proposal_id =
            crate::review_findings_followup::post_merge_review_proposal_id(&conn, &root.id, &root.created_via)?;
        drop(conn);
        let Some(proposal_id) = proposal_id else {
            return Ok(None);
        };

        let proposal = self.worker_proposal(&proposal_id)?;
        let payload = proposal
            .as_ref()
            .and_then(|p| serde_json::from_str::<boss_protocol::ReviewVerdictProposalPayload>(&p.payload_json).ok());
        let verdict = payload
            .as_ref()
            .and_then(|p| serde_json::from_value::<boss_pr_review::SupervisorVerdict>(p.verdict.clone()).ok());
        let batch = match payload.as_ref() {
            Some(p) => self.review_batch(&p.batch_id)?,
            None => None,
        };

        let conn = self.connect()?;
        let origin_task = load_live_origin_task(&conn, root, batch.as_ref())?;
        let origin_record_id = origin_task
            .as_ref()
            .map(|origin| origin.id.clone())
            .or_else(|| batch.as_ref().map(|b| b.cycle_root_id.clone()));
        let pr_number = batch
            .as_ref()
            .map(|b| b.pr_number)
            .or(root.origin_pr_number)
            .or_else(|| {
                origin_task
                    .as_ref()
                    .and_then(|origin| origin.pr_url.as_deref().and_then(stored_pr_number))
            });
        let pr_url = batch
            .as_ref()
            .map(|b| b.pr_url.clone())
            .or_else(|| origin_task.as_ref().and_then(|origin| origin.pr_url.clone()));
        let completed_at = origin_task.as_ref().and_then(|origin| origin.completed_at.clone());
        let recorded_title = origin_record_id
            .as_deref()
            .map(|id| crate::review_scope_gate::recorded_pr_title(&conn, &[id]))
            .transpose()?
            .flatten();
        let merged_date = recorded_merge_date(&conn, origin_record_id.as_deref(), completed_at.as_deref())?;
        drop(conn);

        let capture =
            origin_record_id
                .as_deref()
                .and_then(|id| match self.get_latest_pr_review_guide_source_capture(id) {
                    Ok(capture) => capture,
                    Err(error) => {
                        tracing::warn!(origin_id = id, %error, "original PR source capture unavailable");
                        None
                    }
                });
        let origin_pr = origin_merged_pr_from_records(
            pr_number,
            pr_url,
            capture.as_ref().map(|c| &c.packet),
            recorded_title,
            merged_date,
        );

        let conn = self.connect()?;
        let review = match verdict {
            None => None,
            Some(verdict) => {
                let findings = build_post_merge_findings(&conn, batch.as_ref(), &verdict, &root.description)?;
                let verdict_summary = (!verdict.summary.trim().is_empty()).then_some(verdict.summary);
                Some(
                    PostMergeReviewReport::builder()
                        .maybe_verdict_summary(verdict_summary)
                        .findings(findings)
                        .build(),
                )
            }
        };

        Ok(Some(
            PostMergeReviewFollowup::builder()
                .maybe_origin_pr(origin_pr)
                .maybe_review(review)
                .build(),
        ))
    }
}

fn load_live_origin_task(
    conn: &Connection,
    root: &Task,
    batch: Option<&boss_protocol::ReviewBatch>,
) -> Result<Option<Task>> {
    let task = if let Some(batch) = batch {
        query_task(conn, &batch.cycle_root_id)?
    } else if let Some(short_id) = root.origin_task_short_id {
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM tasks WHERE product_id = ?1 AND short_id = ?2 AND deleted_at IS NULL LIMIT 1",
                params![root.product_id, short_id],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(id) => query_task(conn, &id)?,
            None => None,
        }
    } else {
        None
    };
    Ok(task.filter(|origin| origin.deleted_at.is_none()))
}

fn origin_merged_pr_from_records(
    pr_number: Option<i64>,
    pr_url: Option<String>,
    packet: Option<&boss_pr_review_sources::SourcePacket>,
    recorded_title: Option<String>,
    merged_date: Option<String>,
) -> Option<OriginMergedPr> {
    let title = packet
        .map(|p| p.title.trim())
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
        .or(recorded_title);
    let summary = packet
        .and_then(|p| p.body.as_deref())
        .map(str::trim)
        .filter(|body| !body.is_empty())
        .map(str::to_owned);
    if pr_number.is_none() && pr_url.is_none() && title.is_none() && summary.is_none() && merged_date.is_none() {
        return None;
    }
    Some(
        OriginMergedPr::builder()
            .maybe_pr_number(pr_number)
            .maybe_pr_url(pr_url)
            .maybe_title(title)
            .maybe_summary(summary)
            .maybe_merged_date(merged_date)
            .build(),
    )
}

fn recorded_merge_date(
    conn: &Connection,
    origin_id: Option<&str>,
    completed_at: Option<&str>,
) -> Result<Option<String>> {
    if let Some(origin_id) = origin_id {
        let merged_at: Option<String> = conn
            .query_row(
                "SELECT merged_at FROM pr_family_outcomes WHERE work_item_id = ?1",
                [origin_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(date) = merged_at.as_deref().and_then(format_merged_date) {
            return Ok(Some(date));
        }
    }
    Ok(completed_at.and_then(format_merged_date))
}

/// Inclusion for the follow-up's own findings is the set listed in its
/// persisted description (`parse_revision_findings`), which is the same
/// rendered instruction block `review_verdict_apply` writes after
/// `partition_findings` / `hold_back_standing_rejections`. Scope-expanding
/// findings are labelled from the recorded `pr_review_scope_decisions` row
/// for this cycle, including the originating proposal — not from
/// `suppressed_keys_for_cycle`, which omits that proposal for apply retries.
fn build_post_merge_findings(
    conn: &Connection,
    batch: Option<&boss_protocol::ReviewBatch>,
    verdict: &boss_pr_review::SupervisorVerdict,
    followup_description: &str,
) -> Result<Vec<PostMergeReviewFinding>> {
    let listed = boss_pr_review::parse_revision_findings(followup_description);
    let listed_ids: HashSet<String> = listed.iter().map(|finding| finding.id.clone()).collect();
    let listed_keys: HashSet<String> = listed
        .iter()
        .map(|finding| crate::review_scope_gate::finding_identity_key(&finding.file, &finding.title))
        .collect();
    let description_lists_findings = !listed.is_empty();

    let (answers, previously_rejected) = match batch {
        Some(batch) => {
            let answers = crate::review_scope_gate::recorded_scope_answers_for_cycle(conn, &batch.cycle_root_id)?;
            let standing_rejections =
                crate::review_scope_gate::standing_rejections_for_cycle(conn, &batch.cycle_root_id)?;
            let (_ordinary, previously_rejected) =
                crate::review_scope_gate::hold_back_standing_rejections(&verdict.findings, &standing_rejections);
            (answers, previously_rejected)
        }
        None => (HashMap::new(), Vec::new()),
    };

    let mut out = Vec::with_capacity(verdict.findings.len());
    for finding in &verdict.findings {
        let key = crate::review_scope_gate::finding_identity_key(&finding.file, &finding.title);
        let listed_here = description_lists_findings
            && (finding.id.as_ref().is_some_and(|id| listed_ids.contains(id)) || listed_keys.contains(&key));
        let silenced_standing = previously_rejected.iter().any(|held| {
            held.silenced
                && ((finding.id.is_some() && held.finding_id == finding.id)
                    || crate::review_scope_gate::finding_identity_key(&held.prior.file, &held.prior.title) == key)
        });
        let (included, exclusion_reason) = if listed_here {
            (true, None)
        } else if let Some(decision) = answers.get(&key) {
            scope_decision_inclusion(conn, decision, listed_here, description_lists_findings)?
        } else if finding.scope_expanding {
            let reason = match finding.scope_reason.as_deref() {
                Some(r) => format!("held for scope-gate decision (scope-expanding: {r})"),
                None => "held for scope-gate decision (scope-expanding)".to_owned(),
            };
            (false, Some(reason))
        } else if silenced_standing {
            (
                false,
                Some("excluded due to a prior standing scope rejection on this PR".to_owned()),
            )
        } else if description_lists_findings {
            (
                false,
                Some("not included in this follow-up's recorded findings".to_owned()),
            )
        } else {
            (true, None)
        };

        out.push(
            PostMergeReviewFinding::builder()
                .maybe_id(finding.id.clone())
                .severity(finding.severity.as_str())
                .category(finding.category.as_str())
                .title(finding.title.clone())
                .file(finding.file.clone())
                .maybe_location(finding.location.clone())
                .detail(finding.detail_with_required_changes())
                .included_in_followup(included)
                .maybe_exclusion_reason(exclusion_reason)
                .build(),
        );
    }
    Ok(out)
}

fn scope_decision_inclusion(
    conn: &Connection,
    decision: &crate::review_scope_gate::RecordedScopeAnswer,
    listed_here: bool,
    description_lists_findings: bool,
) -> Result<(bool, Option<String>)> {
    match decision.answer.as_str() {
        "dropped" => Ok((false, Some("dropped as out of scope".to_owned()))),
        "follow_up" => {
            let created_via = format!(
                "{}{}",
                crate::review_scope_gate::CREATED_VIA_FOLLOWUP_PREFIX,
                decision.proposal_id
            );
            let reason = match crate::review_scope_gate::live_task_name_for_created_via(conn, &created_via)? {
                Some(name) => format!("routed to separate work ({name})"),
                None => "routed to separate work".to_owned(),
            };
            Ok((false, Some(reason)))
        }
        "in_scope" => {
            if listed_here || !description_lists_findings {
                Ok((true, None))
            } else {
                let created_via = format!(
                    "{}{}",
                    crate::review_scope_gate::CREATED_VIA_ACCEPTED_PREFIX,
                    decision.proposal_id
                );
                let reason = match crate::review_scope_gate::live_task_name_for_created_via(conn, &created_via)? {
                    Some(name) => format!("accepted as in-scope work on a separate follow-up ({name})"),
                    None => "accepted as in-scope work on a separate revision or follow-up".to_owned(),
                };
                Ok((false, Some(reason)))
            }
        }
        "unanswered" => Ok((false, Some("awaiting scope-gate decision".to_owned()))),
        other => Ok((false, Some(format!("excluded by a recorded scope decision ({other})")))),
    }
}

fn format_merged_date(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<i64>() {
        return chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.format("%Y-%m-%d").to_string());
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&chrono::Utc).format("%Y-%m-%d").to_string());
    }
    None
}

fn context_description(description: String, slim: bool) -> String {
    if slim {
        boss_engine_storage_values::audit_text::strip_engine_audit_lines(&description)
    } else {
        description
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_product, open_db};

    #[test]
    fn automation_context_reads_current_record_and_preserves_deleted_provenance() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let task = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product)
                    .name("Add tests")
                    .build(),
            )
            .unwrap();
        let render = || {
            boss_review_guide::render_guide_context(
                &db.review_guide_task_context(&task.id, "https://github.com/acme/widget/pull/4", "head")
                    .unwrap(),
            )
        };
        assert!(!render().contains("Creating automation"));
        let automation = db
            .create_automation(
                CreateAutomationInput::builder()
                    .product_id(&product)
                    .name("Improve test coverage")
                    .standing_instruction("Test missing behavior without changing product behavior.")
                    .trigger(AutomationTrigger::Schedule {
                        cron: "0 9 * * *".into(),
                        timezone: "UTC".into(),
                    })
                    .build(),
            )
            .unwrap();
        db.stamp_task_source_automation_for_test(&task.id, &automation.id, "todo")
            .unwrap();
        let text = render();
        assert!(text.contains(&format!(
            "Created by A{} · Improve test coverage.",
            automation.short_id.unwrap()
        )));
        assert!(text.contains("Test missing behavior without changing product behavior."));
        db.update_automation(
            &automation.id,
            AutomationPatch {
                name: Some("Cover regressions".into()),
                standing_instruction: Some("Cover regressions only.".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let text = render();
        assert!(text.contains("Cover regressions"));
        assert!(text.contains("Cover regressions only."));
        assert!(!text.contains("Improve test coverage"));
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO automation_dedup_suppressions
             (id, automation_id, surviving_task_id, attempted_name, matched_on, match_key, created_at)
             VALUES ('suppression', ?1, ?2, 'Duplicate tests', 'name', 'tests', '0')",
                params![automation.id, task.id],
            )
            .unwrap();
        db.delete_automation(&automation.id).unwrap();
        assert!(
            db.list_automation_dedup_suppressions(&automation.id)
                .unwrap()
                .is_empty()
        );
        assert!(render().contains("Created by a deleted automation."));
    }

    #[test]
    fn slim_context_counts_beyond_the_control_cap_and_strips_only_treated_notes() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let project = db
            .create_project(CreateProjectInput {
                product_id: product.clone(),
                name: "Large project".into(),
                description: Some("[doc-detector] no pointer".into()),
                goal: Some("Ship the project".into()),
                autostart: false,
                no_design_task: true,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        let create = |name: &str| {
            db.create_task(
                CreateTaskInput::builder()
                    .product_id(&product)
                    .project_id(&project.id)
                    .name(name)
                    .description("Human brief.\n[doc-detector] no pointer\n[parking] audit trail")
                    .build(),
            )
            .unwrap()
        };
        let root = create("Root");
        for i in 0..45 {
            let sibling = create(&format!("Sibling {i}"));
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET status='done', name='Duplicate name' WHERE id=?1",
                    [&sibling.id],
                )
                .unwrap();
        }
        let control = db
            .review_guide_task_context(&root.id, "https://github.com/acme/widget/pull/4", "head")
            .unwrap();
        let treated = db
            .review_guide_task_context_for_launch(&root.id, "https://github.com/acme/widget/pull/4", "head", true)
            .unwrap();
        let rendered = boss_review_guide::render_guide_context(&treated);
        assert!(
            rendered.contains("45 other items in this project (45 done)"),
            "{rendered}"
        );
        assert!(rendered.contains("Human brief."));
        assert!(!rendered.contains("[doc-detector]"));
        assert!(!rendered.contains("[parking]"));
        assert!(!rendered.contains("Summary:"));
        assert!(boss_review_guide::render_guide_context(&control).contains("[doc-detector] no pointer"));
        assert_eq!(
            control,
            db.review_guide_task_context_for_launch(&root.id, "https://github.com/acme/widget/pull/4", "head", false)
                .unwrap()
        );

        let prerequisite = create("Prerequisite");
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET name='Duplicate name' WHERE id=?1", [&prerequisite.id])
            .unwrap();
        let dependent = create("Dependent");
        let conn = db.connect().unwrap();
        for (before, after, relation) in [
            (&prerequisite.id, &root.id, "blocks"),
            (&prerequisite.id, &root.id, "merge_order"),
            (&root.id, &dependent.id, "merge_order"),
        ] {
            conn.execute("INSERT INTO work_item_dependencies (prerequisite_id, dependent_id, relation, created_at) VALUES (?1,?2,?3,'1')", params![before, after, relation]).unwrap();
        }
        drop(conn);
        let rendered = db.slim_project_prompt_context(&project.id, &root.id).unwrap();
        assert!(
            rendered.contains("Duplicate name (todo) — builds on (earlier piece)"),
            "{rendered}"
        );
        assert_eq!(rendered.matches("builds on (earlier piece)").count(), 1);
        assert!(rendered.contains("Dependent (todo) — enabled by this change (later piece)"));
        assert!(rendered.contains("45 other items in this project (45 done)"));
    }

    #[test]
    fn rendered_context_omits_work_item_kind_labels() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let project = db
            .create_project(CreateProjectInput {
                product_id: product_id.clone(),
                name: "Resilient transport".to_owned(),
                description: None,
                goal: None,
                autostart: true,
                no_design_task: false,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id.clone())
                    .name("Cap retry attempts")
                    .description("Retries never stop; cap them.")
                    .build(),
            )
            .unwrap();
        let project_task = db
            .create_task(
                CreateTaskInput::builder()
                    .product_id(product_id)
                    .project_id(project.id)
                    .name("Add retry backoff")
                    .description("Space out retries after failures.")
                    .build(),
            )
            .unwrap();
        for root in [chore, project_task] {
            let context = db
                .review_guide_task_context(&root.id, "https://github.com/acme/widget/pull/4", "head")
                .unwrap();
            let rendered = boss_review_guide::render_guide_context(&context);
            assert!(rendered.contains(&format!("- Title: {}", root.name)));
            assert!(rendered.contains(root.description.as_str()));
            let lower = rendered.to_ascii_lowercase();
            for label in ["kind of work:", "chore", "project task", "project_task", "- kind: task"] {
                assert!(!lower.contains(label), "{label} leaked into {rendered}");
            }
        }
    }

    #[test]
    fn post_merge_followup_context_includes_origin_pr_summary_and_findings() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let origin = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id.clone())
                    .name("Preserve background coordinator context")
                    .description("Keep coordinator state alive across background reloads.")
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks
                 SET status = 'done',
                     pr_url = 'https://github.com/acme/widget/pull/3910',
                     completed_at = '1796169600',
                     completion_summary = 'Preserved coordinator context and unified notes protection.'
                 WHERE id = ?1",
                [&origin.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pr_family_outcomes (work_item_id, opened_at, merged_at, baseline_head, green_tracked)
                 VALUES (?1, '1796083200', '1796256000', 'base123', 1)",
                [&origin.id],
            )
            .unwrap();
        }
        let mut packet = crate::test_support::review_guide_source_packet("base123", "merge456");
        packet.canonical_pr_url = "https://github.com/acme/widget/pull/3910".to_owned();
        packet.pr_number = 3910;
        packet.title = "Preserve background coordinator context".to_owned();
        packet.body = Some("Kept coordinator state alive across background reloads.".to_owned());
        db.persist_pr_review_guide_source_capture(&origin.id, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap();
        let post_input = ReviewBatchCreateInput::builder()
            .cycle_root_id(&origin.id)
            .base_sha("base123")
            .target_sha("merge456")
            .merge_sha("merge456")
            .phase(boss_protocol::ReviewBatchPhase::PostMerge)
            .pr_url("https://github.com/acme/widget/pull/3910")
            .pr_number(3910)
            .classification(
                boss_protocol::ReviewClassification::builder()
                    .changed_files(vec!["src/coordinator.rs".to_owned()])
                    .complexity_flags(vec![])
                    .has_production_code(true)
                    .metadata_missing(vec![])
                    .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                    .profile(boss_protocol::ReviewProfile::Deep)
                    .subsystem_buckets(vec!["src".to_owned()])
                    .additions(10)
                    .deletions(2)
                    .build(),
            )
            .build();
        let ReviewBatchDispatch::Created { batch, .. } = db
            .create_post_merge_review_batch(post_input, "https://github.com/acme/widget")
            .unwrap()
        else {
            panic!("expected post-merge batch");
        };
        let member = &db.review_batch_members(&batch.id).unwrap()[0];
        let exec_id = member.execution_id.as_deref().unwrap();

        let verdict = boss_pr_review::SupervisorVerdict::builder()
            .batch_id(&batch.id)
            .pr_url("https://github.com/acme/widget/pull/3910")
            .target_sha("merge456")
            .phase(boss_protocol::ReviewBatchPhase::PostMerge)
            .summary("Two issues found after merge.")
            .revision_warranted(true)
            .contradictions(vec![])
            .findings(vec![
                boss_pr_review::ConsolidatedFinding::builder()
                    .id("f-1")
                    .severity(boss_pr_review::ReviewFindingSeverity::High)
                    .category(boss_pr_review::ReviewFindingCategory::Correctness)
                    .confidence(boss_pr_review::ReviewFindingConfidence::High)
                    .file("src/coordinator.rs")
                    .location("line 88")
                    .title("Missing lock release on error")
                    .detail("Release the guard before returning early.")
                    .sources(vec!["claude".to_owned()])
                    .build(),
                boss_pr_review::ConsolidatedFinding::builder()
                    .id("f-2")
                    .severity(boss_pr_review::ReviewFindingSeverity::Medium)
                    .category(boss_pr_review::ReviewFindingCategory::Architecture)
                    .confidence(boss_pr_review::ReviewFindingConfidence::Medium)
                    .file("src/notes.rs")
                    .title("Backfill legacy note headers")
                    .detail("Migrate older stored note files.")
                    .sources(vec!["claude".to_owned()])
                    .scope_expanding(true)
                    .scope_reason("A")
                    .build(),
            ])
            .build();
        let payload = boss_protocol::ReviewVerdictProposalPayload {
            batch_id: batch.id.clone(),
            verdict: serde_json::to_value(&verdict).unwrap(),
        };
        let proposal_id = "prop_post_merge_1";
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "INSERT INTO worker_proposals (id, execution_id, kind, state, payload_json, idempotency_key, created_at)
                 VALUES (?1, ?2, 'review_verdict', 'applied', ?3, ?1, '1796169700')",
                params![proposal_id, exec_id, serde_json::to_string(&payload).unwrap()],
            )
            .unwrap();
        }

        let followup = db
            .create_review_findings_followup(
                ReviewFindingsFollowupInsert::builder()
                    .product_id(product_id)
                    .name("Fix post-merge review findings from PR #3910")
                    .created_via(format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}{proposal_id}"))
                    .description("Address ALL findings before closing this follow-up.")
                    .chain_root_id(&origin.id)
                    .build(),
            )
            .unwrap();

        let context = db
            .review_guide_task_context(&followup.id, "https://github.com/acme/widget/pull/3920", "head789")
            .unwrap();
        let pm = context
            .post_merge_review_followup
            .as_ref()
            .expect("post_merge_review_followup must be populated");
        let origin_pr = pm.origin_pr.as_ref().expect("origin_pr must be populated");
        assert_eq!(origin_pr.pr_number, Some(3910));
        assert_eq!(
            origin_pr.title.as_deref(),
            Some("Preserve background coordinator context")
        );
        assert_eq!(
            origin_pr.summary.as_deref(),
            Some("Kept coordinator state alive across background reloads.")
        );
        assert_eq!(origin_pr.merged_date.as_deref(), Some("2026-12-03"));

        let review = pm.review.as_ref().expect("review must be populated");
        assert_eq!(review.findings.len(), 2);
        assert_eq!(review.findings[0].title, "Missing lock release on error");
        assert!(review.findings[0].included_in_followup);
        assert_eq!(review.findings[1].title, "Backfill legacy note headers");
        assert!(!review.findings[1].included_in_followup);
        assert!(
            review.findings[1]
                .exclusion_reason
                .as_deref()
                .unwrap()
                .contains("scope-expanding: A")
        );

        let rendered = boss_review_guide::render_guide_context(&context);
        assert!(rendered.contains("#### Post-merge review follow-up origin"));
        assert!(rendered.contains("- Merged original PR: #3910 (https://github.com/acme/widget/pull/3910)"));
        assert!(rendered.contains("- Merged date: 2026-12-03"));
        assert!(rendered.contains("Missing lock release on error"));
        assert!(rendered.contains("Backfill legacy note headers"));
        assert!(!rendered.contains("Preserved coordinator context and unified notes protection."));
    }

    #[test]
    fn post_merge_followup_context_handles_missing_proposal_without_failing() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let followup = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("Fix post-merge review findings")
                    .created_via(format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}prop_missing"))
                    .description("Fix the reported issue.")
                    .build(),
            )
            .unwrap();

        let context = db
            .review_guide_task_context(&followup.id, "https://github.com/acme/widget/pull/3921", "head000")
            .unwrap();
        let pm = context
            .post_merge_review_followup
            .as_ref()
            .expect("post_merge_review_followup must be populated even when records are missing");
        assert!(pm.origin_pr.is_none());
        assert!(pm.review.is_none());

        let rendered = boss_review_guide::render_guide_context(&context);
        assert!(rendered.contains("Merged original PR: missing from engine records."));
        assert!(rendered.contains("Post-merge review findings: missing from engine records."));
    }

    #[test]
    fn post_merge_followup_uses_captured_pr_metadata_not_task_brief() {
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let origin = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id.clone())
                    .name("Requested work from the origin task brief")
                    .description("Do the requested work described on the task, which is not the merged PR.")
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks
                 SET status = 'done',
                     pr_url = 'https://github.com/acme/widget/pull/4238',
                     completed_at = '1796169600'
                 WHERE id = ?1",
                [&origin.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pr_family_outcomes (work_item_id, opened_at, merged_at, baseline_head, green_tracked)
                 VALUES (?1, '1796083200', '1796342400', 'base', 1)",
                [&origin.id],
            )
            .unwrap();
        }
        let mut packet = crate::test_support::review_guide_source_packet("base", "merge");
        packet.canonical_pr_url = "https://github.com/acme/widget/pull/4238".to_owned();
        packet.pr_number = 4238;
        packet.title = "Gate engine-created follow-ups on in-flight origin work".to_owned();
        packet.body = Some("Gated attention-approved follow-ups on unfinished origins.".to_owned());
        db.persist_pr_review_guide_source_capture(&origin.id, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap();
        let (batch, exec_id) = seed_post_merge_batch(&db, &origin.id, 4238);
        let proposal_id = "prop_capture_mismatch";
        seed_post_merge_proposal(&db, &batch.id, &exec_id, proposal_id, vec![ordinary_finding("f-1")]);
        let followup = db
            .create_review_findings_followup(
                ReviewFindingsFollowupInsert::builder()
                    .product_id(product_id)
                    .name("Fix post-merge review findings from PR #4238")
                    .created_via(format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}{proposal_id}"))
                    .description(finding_description(
                        "f-1",
                        "high",
                        "Missing lock release on error",
                        "src/a.rs",
                    ))
                    .chain_root_id(&origin.id)
                    .build(),
            )
            .unwrap();

        let context = db
            .review_guide_task_context(&followup.id, "https://github.com/acme/widget/pull/4288", "head")
            .unwrap();
        let origin_pr = context
            .post_merge_review_followup
            .as_ref()
            .unwrap()
            .origin_pr
            .as_ref()
            .unwrap();
        assert_eq!(
            origin_pr.title.as_deref(),
            Some("Gate engine-created follow-ups on in-flight origin work")
        );
        assert_eq!(
            origin_pr.summary.as_deref(),
            Some("Gated attention-approved follow-ups on unfinished origins.")
        );
        assert_eq!(origin_pr.merged_date.as_deref(), Some("2026-12-04"));
        let rendered = boss_review_guide::render_guide_context(&context);
        assert!(!rendered.contains("Requested work from the origin task brief"));
        assert!(!rendered.contains("Do the requested work described on the task"));
        assert!(rendered.contains("Gate engine-created follow-ups on in-flight origin work"));
        let capture = db
            .get_latest_pr_review_guide_source_capture(&origin.id)
            .unwrap()
            .unwrap();
        let packet_path = dir.path().join(capture.packet_path.unwrap());
        for corrupt in [true, false] {
            if corrupt {
                std::fs::write(&packet_path, b"invalid packet").unwrap();
            } else {
                std::fs::remove_file(&packet_path).unwrap();
            }
            let context = db
                .review_guide_task_context(&followup.id, "https://github.com/acme/widget/pull/4288", "head")
                .unwrap();
            let origin_pr = context
                .post_merge_review_followup
                .as_ref()
                .unwrap()
                .origin_pr
                .as_ref()
                .unwrap();
            assert_eq!(origin_pr.summary, None);
            let rendered = boss_review_guide::render_guide_context(&context);
            assert!(rendered.contains("Original PR summary: missing from engine records"));
        }
    }

    #[test]
    fn post_merge_followup_emits_batch_pr_identity_when_origin_task_is_gone() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let origin = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id.clone())
                    .name("Origin that will disappear")
                    .description("Task brief that must not be reused as the PR title.")
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET pr_url = 'https://github.com/acme/widget/pull/4238' WHERE id = ?1",
                [&origin.id],
            )
            .unwrap();
        }
        let (batch, exec_id) = seed_post_merge_batch(&db, &origin.id, 4238);
        let proposal_id = "prop_origin_gone";
        seed_post_merge_proposal(&db, &batch.id, &exec_id, proposal_id, vec![ordinary_finding("f-1")]);
        let followup = db
            .create_review_findings_followup(
                ReviewFindingsFollowupInsert::builder()
                    .product_id(product_id)
                    .name("Fix post-merge review findings")
                    .created_via(format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}{proposal_id}"))
                    .description("Address ALL findings before closing this follow-up.")
                    .chain_root_id(&origin.id)
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute("UPDATE tasks SET deleted_at = '1796169700' WHERE id = ?1", [&origin.id])
                .unwrap();
        }

        let context = db
            .review_guide_task_context(&followup.id, "https://github.com/acme/widget/pull/4288", "head")
            .unwrap();
        let origin_pr = context
            .post_merge_review_followup
            .as_ref()
            .unwrap()
            .origin_pr
            .as_ref()
            .expect("batch PR identity must still be emitted");
        assert_eq!(origin_pr.pr_number, Some(4238));
        assert_eq!(
            origin_pr.pr_url.as_deref(),
            Some("https://github.com/acme/widget/pull/4238")
        );
        assert!(origin_pr.title.is_none());
        assert!(origin_pr.summary.is_none());
        let rendered = boss_review_guide::render_guide_context(&context);
        assert!(rendered.contains("- Merged original PR: #4238 (https://github.com/acme/widget/pull/4238)"));
        assert!(rendered.contains("Original PR title: missing from engine records."));
        assert!(!rendered.contains("Origin that will disappear"));
    }

    #[test]
    fn post_merge_followup_renders_recorded_scope_dispositions() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let origin = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id.clone())
                    .name("Merged origin")
                    .description("Origin work.")
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'done', pr_url = 'https://github.com/acme/widget/pull/3910' WHERE id = ?1",
                [&origin.id],
            )
            .unwrap();
        }
        let (batch, exec_id) = seed_post_merge_batch(&db, &origin.id, 3910);
        let proposal_id = "prop_scope_answers";
        let findings = vec![
            ordinary_finding("f-ordinary"),
            scope_finding("f-dropped", "Dropped extra API", "src/drop.rs"),
            scope_finding("f-follow", "Route notes migration", "src/notes.rs"),
            scope_finding("f-inscope", "Rename unfinished origin", "src/rename.rs"),
            scope_finding("f-open", "Awaiting human choice", "src/open.rs"),
        ];
        seed_post_merge_proposal(&db, &batch.id, &exec_id, proposal_id, findings);
        insert_scope_decision(
            &db,
            &origin.id,
            proposal_id,
            "f-dropped",
            "src/drop.rs",
            "Dropped extra API",
            "dropped",
        );
        insert_scope_decision(
            &db,
            &origin.id,
            proposal_id,
            "f-follow",
            "src/notes.rs",
            "Route notes migration",
            "follow_up",
        );
        insert_scope_decision(
            &db,
            &origin.id,
            proposal_id,
            "f-inscope",
            "src/rename.rs",
            "Rename unfinished origin",
            "in_scope",
        );
        insert_scope_decision(
            &db,
            &origin.id,
            proposal_id,
            "f-open",
            "src/open.rs",
            "Awaiting human choice",
            "unanswered",
        );
        db.create_chore(
            CreateChoreInput::builder()
                .product_id(product_id.clone())
                .name("Notes migration follow-up")
                .created_via(format!(
                    "{}{proposal_id}",
                    crate::review_scope_gate::CREATED_VIA_FOLLOWUP_PREFIX
                ))
                .autostart(false)
                .force_duplicate(true)
                .build(),
        )
        .unwrap();
        db.create_chore(
            CreateChoreInput::builder()
                .product_id(product_id.clone())
                .name("Rename unfinished origin follow-up")
                .created_via(format!(
                    "{}{proposal_id}",
                    crate::review_scope_gate::CREATED_VIA_ACCEPTED_PREFIX
                ))
                .autostart(false)
                .force_duplicate(true)
                .build(),
        )
        .unwrap();
        let followup = db
            .create_review_findings_followup(
                ReviewFindingsFollowupInsert::builder()
                    .product_id(product_id)
                    .name("Fix post-merge review findings from PR #3910")
                    .created_via(format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}{proposal_id}"))
                    .description(finding_description(
                        "f-ordinary",
                        "high",
                        "Missing lock release on error",
                        "src/a.rs",
                    ))
                    .chain_root_id(&origin.id)
                    .build(),
            )
            .unwrap();

        let context = db
            .review_guide_task_context(&followup.id, "https://github.com/acme/widget/pull/3920", "head")
            .unwrap();
        let review = context
            .post_merge_review_followup
            .as_ref()
            .unwrap()
            .review
            .as_ref()
            .unwrap();
        let by_id: std::collections::HashMap<_, _> =
            review.findings.iter().map(|f| (f.id.clone().unwrap(), f)).collect();
        assert!(by_id["f-ordinary"].included_in_followup);
        assert!(!by_id["f-dropped"].included_in_followup);
        assert_eq!(
            by_id["f-dropped"].exclusion_reason.as_deref(),
            Some("dropped as out of scope")
        );
        assert!(!by_id["f-follow"].included_in_followup);
        assert_eq!(
            by_id["f-follow"].exclusion_reason.as_deref(),
            Some("routed to separate work (Notes migration follow-up)")
        );
        assert!(!by_id["f-inscope"].included_in_followup);
        assert_eq!(
            by_id["f-inscope"].exclusion_reason.as_deref(),
            Some("accepted as in-scope work on a separate follow-up (Rename unfinished origin follow-up)")
        );
        assert!(!by_id["f-open"].included_in_followup);
        assert_eq!(
            by_id["f-open"].exclusion_reason.as_deref(),
            Some("awaiting scope-gate decision")
        );
    }

    #[test]
    fn post_merge_scope_gate_followup_gets_origin_block_and_includes_listed_findings() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let origin = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id.clone())
                    .name("Merged origin")
                    .description("Origin work.")
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'done', pr_url = 'https://github.com/acme/widget/pull/3910' WHERE id = ?1",
                [&origin.id],
            )
            .unwrap();
        }
        let (batch, exec_id) = seed_post_merge_batch(&db, &origin.id, 3910);
        let proposal_id = "prop_scope_followup_guide";
        seed_post_merge_proposal(
            &db,
            &batch.id,
            &exec_id,
            proposal_id,
            vec![scope_finding("f-follow", "Route notes migration", "src/notes.rs")],
        );
        insert_scope_decision(
            &db,
            &origin.id,
            proposal_id,
            "f-follow",
            "src/notes.rs",
            "Route notes migration",
            "follow_up",
        );
        let followup = db
            .create_review_findings_followup(
                ReviewFindingsFollowupInsert::builder()
                    .product_id(product_id)
                    .name("Notes migration follow-up")
                    .created_via(format!("{CREATED_VIA_FOLLOWUP_PREFIX}{proposal_id}"))
                    .description(finding_description(
                        "f-follow",
                        "medium",
                        "Route notes migration",
                        "src/notes.rs",
                    ))
                    .chain_root_id(&origin.id)
                    .build(),
            )
            .unwrap();

        let context = db
            .review_guide_task_context(&followup.id, "https://github.com/acme/widget/pull/3920", "head")
            .unwrap();
        let pm = context
            .post_merge_review_followup
            .as_ref()
            .expect("scope-gate follow-up from a post-merge verdict must get origin context");
        let origin_pr = pm.origin_pr.as_ref().expect("origin_pr must be populated");
        assert_eq!(origin_pr.pr_number, Some(3910));
        let review = pm.review.as_ref().expect("review must be populated");
        assert_eq!(review.findings.len(), 1);
        assert_eq!(review.findings[0].title, "Route notes migration");
        assert!(
            review.findings[0].included_in_followup,
            "finding listed in this follow-up must be included, not labelled as routed elsewhere"
        );
        assert!(review.findings[0].exclusion_reason.is_none());
        let rendered = boss_review_guide::render_guide_context(&context);
        assert!(rendered.contains("#### Post-merge review follow-up origin"));
        assert!(rendered.contains("- Merged original PR: #3910"));
        assert!(rendered.contains("Route notes migration"));
        assert!(!rendered.contains("routed to separate work"));
    }

    #[test]
    fn followup_provenance_agrees_for_legacy_and_scope_prefixes() {
        for phase in ["pre_merge", "post_merge"] {
            for prefix in [
                CREATED_VIA_PR_REVIEW_PREFIX,
                CREATED_VIA_FOLLOWUP_PREFIX,
                CREATED_VIA_ACCEPTED_PREFIX,
            ] {
                let (_dir, db) = open_db();
                let product_id = create_product(&db);
                let origin = db
                    .create_chore(
                        CreateChoreInput::builder()
                            .product_id(product_id.clone())
                            .name("Origin")
                            .build(),
                    )
                    .unwrap();
                let (batch, exec_id) = seed_post_merge_batch(&db, &origin.id, 3910);
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE pr_review_batches SET phase = ?1 WHERE id = ?2",
                        params![phase, batch.id],
                    )
                    .unwrap();
                let proposal_id = "prop_phase";
                seed_post_merge_proposal(&db, &batch.id, &exec_id, proposal_id, vec![ordinary_finding("f-1")]);
                let followup = db
                    .create_chore(
                        CreateChoreInput::builder()
                            .product_id(product_id)
                            .name("Review follow-up")
                            .created_via(format!("{prefix}{proposal_id}"))
                            .build(),
                    )
                    .unwrap();
                let context = db
                    .review_guide_task_context(&followup.id, "https://github.com/acme/widget/pull/4288", "head")
                    .unwrap();
                assert_eq!(
                    context.post_merge_review_followup.is_some(),
                    phase == "post_merge",
                    "{phase} {prefix}"
                );
                assert_eq!(
                    db.family_minted_by_post_merge_review(&followup.id).unwrap(),
                    phase == "post_merge",
                    "{phase} {prefix}"
                );
            }
        }
    }

    #[test]
    fn non_blocking_routed_followup_resolves_post_merge_review_provenance() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let origin = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id.clone())
                    .name("Origin")
                    .build(),
            )
            .unwrap();
        let (batch, exec_id) = seed_post_merge_batch(&db, &origin.id, 3910);
        let proposal_id = "prop_non_blocking_post_merge";
        seed_post_merge_proposal(&db, &batch.id, &exec_id, proposal_id, vec![ordinary_finding("f-1")]);
        let verdict_id = "rvv_non_blocking_post_merge";
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO pr_review_verdicts (
                 id, execution_id, work_item_id, head_sha, findings_count,
                 revision_warranted, gate_outcome, created_at, batch_id, proposal_id
             ) VALUES (?1, ?2, ?3, 'merge456', 1, 0, 'completed_clean', '1796169700', ?4, ?5)",
            params![verdict_id, exec_id, origin.id, batch.id, proposal_id],
        )
        .unwrap();
        drop(conn);

        let created_via = format!(
            "{}{verdict_id}:follow_up_after_merge:0123456789abcdef",
            crate::review::non_blocking_finding_routing::NON_BLOCKING_CREATED_VIA_PREFIX
        );
        let followup = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("Routed post-merge follow-up")
                    .created_via(created_via)
                    .build(),
            )
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO pr_review_finding_routes (
                 verdict_id, finding_id, action, destination_task_id,
                 chain_root_id, routed_at, routed_by
             ) VALUES (?1, 'f-1', 'follow_up_after_merge', ?2, ?3, '1796169700', 'human')",
            params![verdict_id, followup.id, origin.id],
        )
        .unwrap();
        drop(conn);

        let context = db
            .review_guide_task_context(&followup.id, "https://github.com/acme/widget/pull/3910", "merge456")
            .unwrap();
        let post_merge = context
            .post_merge_review_followup
            .as_ref()
            .expect("routed post-merge follow-up must resolve its verdict");
        assert_eq!(post_merge.origin_pr.as_ref().and_then(|pr| pr.pr_number), Some(3910));
        assert!(db.family_minted_by_post_merge_review(&followup.id).unwrap());

        // The created_via parser must also resolve the same verdict when the
        // route row is not the only link available.
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM pr_review_finding_routes WHERE destination_task_id = ?1",
                params![followup.id],
            )
            .unwrap();
        assert!(db.family_minted_by_post_merge_review(&followup.id).unwrap());
    }

    fn seed_post_merge_batch(db: &WorkDb, origin_id: &str, pr_number: i64) -> (boss_protocol::ReviewBatch, String) {
        let pr_url = format!("https://github.com/acme/widget/pull/{pr_number}");
        let post_input = ReviewBatchCreateInput::builder()
            .cycle_root_id(origin_id)
            .base_sha("base123")
            .target_sha("merge456")
            .merge_sha("merge456")
            .phase(boss_protocol::ReviewBatchPhase::PostMerge)
            .pr_url(&pr_url)
            .pr_number(pr_number)
            .classification(
                boss_protocol::ReviewClassification::builder()
                    .changed_files(vec!["src/coordinator.rs".to_owned()])
                    .complexity_flags(vec![])
                    .has_production_code(true)
                    .metadata_missing(vec![])
                    .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                    .profile(boss_protocol::ReviewProfile::Deep)
                    .subsystem_buckets(vec!["src".to_owned()])
                    .additions(10)
                    .deletions(2)
                    .build(),
            )
            .build();
        let ReviewBatchDispatch::Created { batch, .. } = db
            .create_post_merge_review_batch(post_input, "https://github.com/acme/widget")
            .unwrap()
        else {
            panic!("expected post-merge batch");
        };
        let exec_id = db.review_batch_members(&batch.id).unwrap()[0]
            .execution_id
            .clone()
            .unwrap();
        (batch, exec_id)
    }

    fn seed_post_merge_proposal(
        db: &WorkDb,
        batch_id: &str,
        exec_id: &str,
        proposal_id: &str,
        findings: Vec<boss_pr_review::ConsolidatedFinding>,
    ) {
        let verdict = boss_pr_review::SupervisorVerdict::builder()
            .batch_id(batch_id)
            .pr_url("https://github.com/acme/widget/pull/3910")
            .target_sha("merge456")
            .phase(boss_protocol::ReviewBatchPhase::PostMerge)
            .summary("Findings after merge.")
            .revision_warranted(true)
            .contradictions(vec![])
            .findings(findings)
            .build();
        let payload = boss_protocol::ReviewVerdictProposalPayload {
            batch_id: batch_id.to_owned(),
            verdict: serde_json::to_value(&verdict).unwrap(),
        };
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO worker_proposals (id, execution_id, kind, state, payload_json, idempotency_key, created_at)
             VALUES (?1, ?2, 'review_verdict', 'applied', ?3, ?1, '1796169700')",
            params![proposal_id, exec_id, serde_json::to_string(&payload).unwrap()],
        )
        .unwrap();
    }

    fn ordinary_finding(id: &str) -> boss_pr_review::ConsolidatedFinding {
        boss_pr_review::ConsolidatedFinding::builder()
            .id(id)
            .severity(boss_pr_review::ReviewFindingSeverity::High)
            .category(boss_pr_review::ReviewFindingCategory::Correctness)
            .confidence(boss_pr_review::ReviewFindingConfidence::High)
            .file("src/a.rs")
            .title("Missing lock release on error")
            .detail("Release the guard.")
            .sources(vec!["claude".to_owned()])
            .build()
    }

    fn scope_finding(id: &str, title: &str, file: &str) -> boss_pr_review::ConsolidatedFinding {
        boss_pr_review::ConsolidatedFinding::builder()
            .id(id)
            .severity(boss_pr_review::ReviewFindingSeverity::Medium)
            .category(boss_pr_review::ReviewFindingCategory::Architecture)
            .confidence(boss_pr_review::ReviewFindingConfidence::Medium)
            .file(file)
            .title(title)
            .detail("Scope-expanding work.")
            .sources(vec!["claude".to_owned()])
            .scope_expanding(true)
            .scope_reason("A")
            .build()
    }

    fn finding_description(id: &str, severity: &str, title: &str, file: &str) -> String {
        format!(
            "Automated PR review of PR #3910 found 1 finding(s) requiring attention.\n\
             Address ALL findings before closing this follow-up.\n\n\
             ### [{severity}] {title}\n\
             **Finding id:** `{id}`  \n\
             **Sources:** `claude`  \n\
             **File:** `{file}`  \n\
             **Category:** correctness  \n\
             **Confidence:** high\n\n\
             Release the guard.\n"
        )
    }

    fn insert_scope_decision(
        db: &WorkDb,
        origin_id: &str,
        proposal_id: &str,
        finding_id: &str,
        file: &str,
        title: &str,
        answer: &str,
    ) {
        let conn = db.connect().unwrap();
        let product_id: String = conn
            .query_row("SELECT product_id FROM tasks WHERE id = ?1", [origin_id], |row| {
                row.get(0)
            })
            .unwrap();
        let answered_at: Option<i64> = (answer != "unanswered").then_some(1796169800);
        conn.execute(
            "INSERT INTO pr_review_scope_decisions (
                 id, product_id, work_item_id, decision_task_id, proposal_id, pr_number, review_round,
                 finding_id, finding_file, finding_title, finding_key, severity, scope_reason,
                 trigger_a, trigger_b, trigger_c, trigger_d, answer, raised_at, answered_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 3910, 1, ?6, ?7, ?8, ?9, 'medium', 'A', 1, 0, 0, 0, ?10, 1796169700, ?11)",
            params![
                format!("rsd_{finding_id}"),
                product_id,
                origin_id,
                format!("dec_{finding_id}"),
                proposal_id,
                finding_id,
                file,
                title,
                crate::review_scope_gate::finding_identity_key(file, title),
                answer,
                answered_at,
            ],
        )
        .unwrap();
    }

    #[test]
    fn review_guide_context_includes_latest_file_count_allowance() {
        let (_dir, db) = open_db();
        let product_id = create_product(&db);
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name("Expand wire types")
                    .description("Add allowance wire fields.")
                    .build(),
            )
            .unwrap();
        {
            let conn = db.connect().unwrap();
            file_count_allowance::record_in_tx(&conn, &chore.id, 32, 30, "exec_1", "2026-12-06T17:30:00Z").unwrap();
        }
        let context = db
            .review_guide_task_context(&chore.id, "https://github.com/acme/widget/pull/9", "head")
            .unwrap();
        assert_eq!(
            context.file_count_allowance.as_deref(),
            Some("32 / 30 files: within small-overage allowance")
        );
        let rendered = boss_review_guide::render_guide_context(&context);
        assert!(rendered.contains("#### File-count allowance"));
        assert!(rendered.contains("32 / 30 files: within small-overage allowance"));
    }
}
