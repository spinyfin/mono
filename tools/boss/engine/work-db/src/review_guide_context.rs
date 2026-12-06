//! Orientation inputs for a review guide: the originating task, the
//! revisions filed against its PR, and the containing project.
//!
//! A guide covers a whole PR, and every revision shares its chain root's PR
//! (see [`chain_root`]), so the originating task is always the chain root.
//! Everything here is required context rather than best-effort: when the
//! root, a revision, or the project cannot be loaded this returns an error
//! naming what was missing, so the guide run fails visibly instead of
//! producing a guide with no orientation.

use boss_review_guide::{
    GuideContext, OriginMergedPr, PostMergeReviewFinding, PostMergeReviewFollowup, PostMergeReviewReport, RelatedWork,
    Relation, Revision, RevisionOrigin, RootTask,
};

use super::*;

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
    /// Gather the orientation inputs for the guide on `root_task_id`'s PR,
    /// pinned at `head_sha`. Errors when the root, the project it names, or
    /// any revision row cannot be read.
    pub fn review_guide_task_context(&self, root_task_id: &str, pr_url: &str, head_sha: &str) -> Result<GuideContext> {
        let conn = self.connect()?;
        let root = query_task(&conn, root_task_id)
            .with_context(|| format!("loading the originating task {root_task_id} for its review guide"))?
            .with_context(|| {
                format!("review guide orientation needs the originating task, but task {root_task_id} does not exist")
            })?;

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
                    .description(task.description)
                    .status(task.status.as_str())
                    .produced_pinned_head(head_revision.as_deref() == Some(id.as_str()))
                    .build(),
            ));
        }
        revisions.sort_by(|a, b| a.0.cmp(&b.0));

        let mut project = match root.project_id.as_deref() {
            Some(project_id) => Some(self.project_context(&conn, project_id, root_task_id)?),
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
            .root(
                RootTask::builder()
                    .name(root.name)
                    .description(root.description)
                    .build(),
            )
            .revisions(revisions.into_iter().map(|(_, revision)| revision).collect())
            .maybe_project(project)
            .maybe_post_merge_review_followup(post_merge_review_followup)
            .build())
    }

    fn project_context(
        &self,
        conn: &Connection,
        project_id: &str,
        root_task_id: &str,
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
        for (relation, sql) in [
            (
                Relation::BuildsOn,
                "SELECT t.name, t.status FROM work_item_dependencies d
                 JOIN tasks t ON t.id = d.prerequisite_id
                 WHERE d.dependent_id = ?1 AND d.relation = 'blocks' AND t.deleted_at IS NULL
                 ORDER BY t.created_at",
            ),
            (
                Relation::Enables,
                "SELECT t.name, t.status FROM work_item_dependencies d
                 JOIN tasks t ON t.id = d.dependent_id
                 WHERE d.prerequisite_id = ?1 AND d.relation = 'blocks' AND t.deleted_at IS NULL
                 ORDER BY t.created_at",
            ),
        ] {
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map([root_task_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (name, status) = row.with_context(|| format!("loading project work related to {root_task_id}"))?;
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
            "SELECT name, status FROM tasks
             WHERE project_id = ?1 AND id <> ?2 AND deleted_at IS NULL
               AND kind NOT IN ('revision', 'design_postmortem') AND status <> 'archived'
             ORDER BY COALESCE(ordinal, 0), created_at",
        )?;
        let rows = stmt.query_map(params![project_id, root_task_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (name, status) = row.with_context(|| format!("loading the tasks of project {project_id}"))?;
            if !related.iter().any(|work| work.name == name) {
                related.push(
                    RelatedWork::builder()
                        .name(name)
                        .relation(Relation::Related)
                        .status(status)
                        .build(),
                );
            }
        }
        related.truncate(MAX_RELATED_WORK);

        Ok(boss_review_guide::Project::builder()
            .name(project.name)
            .goal(project.goal)
            .description(project.description)
            .related_work(related)
            .build())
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
        let proposal_id = if let Some(id) = root.created_via.strip_prefix(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX) {
            Some(id.to_owned())
        } else if let Some(id) = root.created_via.strip_prefix(CREATED_VIA_PR_REVIEW_PREFIX) {
            let conn = self.connect()?;
            let is_post_merge: bool = conn.query_row(
                "SELECT EXISTS (
                    SELECT 1 FROM worker_proposals p
                    JOIN pr_review_batch_members m ON m.execution_id = p.execution_id
                    JOIN pr_review_batches b ON b.id = m.batch_id
                    WHERE p.id = ?1 AND b.phase = 'post_merge'
                )",
                [id],
                |row| row.get(0),
            )?;
            is_post_merge.then(|| id.to_owned())
        } else {
            None
        };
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
        let origin_task = if let Some(batch) = &batch {
            query_task(&conn, &batch.cycle_root_id)?
        } else if let Some(short_id) = root.origin_task_short_id {
            let id: Option<String> = conn
                .query_row(
                    "SELECT id FROM tasks WHERE product_id = ?1 AND short_id = ?2 AND deleted_at IS NULL LIMIT 1",
                    params![root.product_id, short_id],
                    |row| row.get(0),
                )
                .optional()?;
            match id {
                Some(id) => query_task(&conn, &id)?,
                None => None,
            }
        } else {
            None
        };

        let origin_pr = origin_task.map(|origin| {
            let pr_number = batch
                .as_ref()
                .map(|b| b.pr_number)
                .or(root.origin_pr_number)
                .or_else(|| origin.pr_url.as_deref().and_then(stored_pr_number));
            let pr_url = batch.as_ref().map(|b| b.pr_url.clone()).or(origin.pr_url.clone());
            let summary = combine_origin_summary(origin.completion_summary.as_deref(), &origin.description);
            let merged_date = origin.completed_at.as_deref().and_then(format_merged_date);
            OriginMergedPr::builder()
                .maybe_pr_number(pr_number)
                .maybe_pr_url(pr_url)
                .title(origin.name)
                .maybe_summary(summary)
                .maybe_merged_date(merged_date)
                .build()
        });

        let review = match verdict {
            None => None,
            Some(verdict) => {
                let findings = build_post_merge_findings(&conn, batch.as_ref(), &proposal_id, &verdict)?;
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

fn build_post_merge_findings(
    conn: &Connection,
    batch: Option<&boss_protocol::ReviewBatch>,
    proposal_id: &str,
    verdict: &boss_pr_review::SupervisorVerdict,
) -> Result<Vec<PostMergeReviewFinding>> {
    let (suppressed_keys, previously_rejected) = match batch {
        Some(batch) => {
            let suppressed_keys =
                crate::review_scope_gate::suppressed_keys_for_cycle(conn, &batch.cycle_root_id, Some(proposal_id))?;
            let standing_rejections =
                crate::review_scope_gate::standing_rejections_for_cycle(conn, &batch.cycle_root_id)?;
            let partitioned = crate::review_scope_gate::partition_findings(&verdict.findings, &suppressed_keys);
            let (_ordinary, previously_rejected) =
                crate::review_scope_gate::hold_back_standing_rejections(&partitioned.ordinary, &standing_rejections);
            (suppressed_keys, previously_rejected)
        }
        None => (HashSet::new(), Vec::new()),
    };

    Ok(verdict
        .findings
        .iter()
        .map(|finding| {
            let key = crate::review_scope_gate::finding_identity_key(&finding.file, &finding.title);
            let (included, exclusion_reason) = if finding.scope_expanding {
                if suppressed_keys.contains(&key) {
                    (
                        false,
                        Some(
                            "excluded by an existing scope decision (dropped, routed to separate work, or awaiting decision)"
                                .to_owned(),
                        ),
                    )
                } else {
                    let reason = match finding.scope_reason.as_deref() {
                        Some(r) => format!("held for scope-gate decision (scope-expanding: {r})"),
                        None => "held for scope-gate decision (scope-expanding)".to_owned(),
                    };
                    (false, Some(reason))
                }
            } else if previously_rejected.iter().any(|held| {
                held.silenced
                    && ((finding.id.is_some() && held.finding_id == finding.id)
                        || crate::review_scope_gate::finding_identity_key(&held.prior.file, &held.prior.title) == key)
            }) {
                (
                    false,
                    Some("excluded due to a prior standing scope rejection on this PR".to_owned()),
                )
            } else {
                (true, None)
            };

            PostMergeReviewFinding::builder()
                .maybe_id(finding.id.clone())
                .severity(finding.severity.as_str())
                .category(finding.category.as_str())
                .title(finding.title.clone())
                .file(finding.file.clone())
                .maybe_location(finding.location.clone())
                .detail(finding.detail.clone())
                .included_in_followup(included)
                .maybe_exclusion_reason(exclusion_reason)
                .build()
        })
        .collect())
}

fn combine_origin_summary(completion_summary: Option<&str>, description: &str) -> Option<String> {
    let cs = completion_summary.map(str::trim).filter(|s| !s.is_empty());
    let desc = (!description.trim().is_empty()).then(|| description.trim());
    match (cs, desc) {
        (Some(c), Some(d)) if c != d => Some(format!("{c}\n\n{d}")),
        (Some(c), _) => Some(c.to_owned()),
        (None, Some(d)) => Some(d.to_owned()),
        (None, None) => None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_product, open_db};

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
        }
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
        assert_eq!(origin_pr.title, "Preserve background coordinator context");
        assert!(
            origin_pr
                .summary
                .as_deref()
                .unwrap()
                .contains("Preserved coordinator context and unified notes protection.")
        );
        assert_eq!(origin_pr.merged_date.as_deref(), Some("2026-12-02"));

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
        assert!(rendered.contains("- Merged date: 2026-12-02"));
        assert!(rendered.contains("Missing lock release on error"));
        assert!(rendered.contains("Backfill legacy note headers"));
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
}
