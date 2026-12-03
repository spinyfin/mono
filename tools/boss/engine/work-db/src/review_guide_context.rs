//! Orientation inputs for a review guide: the originating task, the
//! revisions filed against its PR, and the containing project.
//!
//! A guide covers a whole PR, and every revision shares its chain root's PR
//! (see [`chain_root`]), so the originating task is always the chain root.
//! Everything here is required context rather than best-effort: when the
//! root, a revision, or the project cannot be loaded this returns an error
//! naming what was missing, so the guide run fails visibly instead of
//! producing a guide with no orientation.

use boss_review_guide::{GuideContext, RelatedWork, Relation, Revision, RevisionOrigin, RootTask};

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
                    .description(context_description(task.description, slim))
                    .status(task.status.as_str())
                    .produced_pinned_head(head_revision.as_deref() == Some(id.as_str()))
                    .build(),
            ));
        }
        revisions.sort_by(|a, b| a.0.cmp(&b.0));

        let mut project = match root.project_id.as_deref() {
            Some(project_id) => Some(self.project_context(&conn, project_id, root_task_id, slim)?),
            None => None,
        };
        // Resolving the design document connects again; release this
        // connection first or the pool deadlocks against itself.
        drop(conn);
        if let (Some(project), Some(project_id)) = (project.as_mut(), root.project_id.as_deref()) {
            project.design_doc = self.design_doc_reference(project_id)?;
        }

        Ok(GuideContext::builder()
            .slim_project(slim)
            .root(
                RootTask::builder()
                    .name(root.name)
                    .description(context_description(root.description, slim))
                    .build(),
            )
            .revisions(revisions.into_iter().map(|(_, revision)| revision).collect())
            .maybe_project(project)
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
}
