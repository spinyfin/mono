//! Builds the summary, inline parts and sources of a work item from its
//! recorded [`CreationTrigger`], replacing the `created_via` heuristics.

use boss_protocol::{
    CreationTrigger, TriggerCiBuild, TriggerDoc, TriggerPullRequest, TriggerSplitStep, WorkProvenance,
    WorkProvenanceAvailability, WorkProvenanceCreatorKind, WorkProvenancePart, WorkProvenanceSource,
};

use super::{Prefetch, pr_source, trigger_refs, work_item_source};

/// Record `trigger` on `provenance`, replacing its explanation when the
/// trigger says more than the assembled one.
pub(super) fn apply(provenance: &mut WorkProvenance, trigger: &CreationTrigger, pf: &Prefetch) {
    provenance.trigger = Some(trigger.clone());
    match trigger {
        // A direct request adds nothing to the worker, chat or app line, which
        // carries the source links. The generic engine and unknown lines say
        // nothing, so they are replaced — except an unidentified CLI RPC whose
        // neutral "Created from the command line" wording is already exact.
        CreationTrigger::DirectRequest { .. }
            if !matches!(
                provenance.creator_kind,
                WorkProvenanceCreatorKind::LegacyUnknown | WorkProvenanceCreatorKind::EngineAuto
            ) || (provenance.creator_kind == WorkProvenanceCreatorKind::LegacyUnknown
                && matches!(provenance.created_via.as_deref(), Some("cli" | "bossctl"))
                && provenance.summary == "Created from the command line") =>
        {
            return;
        }
        // The assembled line for these already names the origin, together with
        // its proposal and attention records, so it is kept. The trigger's own
        // line stands in only when that origin cannot be found.
        CreationTrigger::PrerequisiteSplit { .. }
        | CreationTrigger::WorkerFollowupProposal { .. }
        | CreationTrigger::CoordinatorCandidate { .. }
        | CreationTrigger::DeferredScope { .. }
        | CreationTrigger::IdeaGraduation { .. }
            if provenance
                .sources
                .iter()
                .any(|source| matches!(source, WorkProvenanceSource::SplitFollowup { unavailable: false, .. })) =>
        {
            return;
        }
        // The assembled line for review work already names the PR, the kind of
        // review and its finding count, and links the review batch and the
        // origin item, so it is kept.
        CreationTrigger::ReviewFindings { .. } | CreationTrigger::ReviewScopeGate { .. }
            if provenance
                .sources
                .iter()
                .any(|source| matches!(source, WorkProvenanceSource::ReviewBatch { .. })) =>
        {
            return;
        }
        // The gatekeeper line is assembled from this trigger's event.
        CreationTrigger::GatekeeperAction { .. } => return,
        _ => {}
    }
    let mut line = Line::default();
    describe(&mut line, trigger, pf);
    provenance.summary = line.summary;
    // As elsewhere, plain-text parts would only duplicate the summary.
    provenance.parts = if line.parts.iter().all(|p| matches!(p, WorkProvenancePart::Text { .. })) {
        Vec::new()
    } else {
        line.parts
    };
    provenance.sources = line.sources;
    provenance.availability = WorkProvenanceAvailability::Recorded;
}

#[derive(Default)]
struct Line {
    summary: String,
    parts: Vec<WorkProvenancePart>,
    sources: Vec<WorkProvenanceSource>,
}

impl Line {
    fn text(&mut self, text: &str) -> &mut Self {
        self.summary.push_str(text);
        self.parts.push(WorkProvenancePart::Text { text: text.to_owned() });
        self
    }

    /// A source named inline.
    fn link(&mut self, source: WorkProvenanceSource, label: String) -> &mut Self {
        self.summary.push_str(&label);
        self.parts.push(WorkProvenancePart::Source {
            source_index: self.sources.len(),
            label,
        });
        self.sources.push(source);
        self
    }

    fn item(&mut self, id: &str, pf: &Prefetch) -> &mut Self {
        let (source, label) = work_item_source(id, pf);
        self.link(source, label)
    }

    fn project(&mut self, id: &str, pf: &Prefetch) -> &mut Self {
        let row = pf.trigger_refs.projects.get(id);
        let label = row.map_or_else(|| "unavailable project".to_owned(), |p| p.name.clone());
        self.link(
            WorkProvenanceSource::Project {
                id: id.to_owned(),
                name: row.map(|p| p.name.clone()),
                product_id: row.map(|p| p.product_id.clone()),
                unavailable: row.is_none(),
            },
            label,
        )
    }

    /// The work item something came from, or else its project.
    fn origin(&mut self, item_id: Option<&str>, project_id: Option<&str>, pf: &Prefetch) {
        if let Some(id) = item_id {
            self.text(" from ").item(id, pf);
        } else if let Some(id) = project_id {
            self.text(" in project ").project(id, pf);
        }
    }

    /// What review comments were left on: a work item, a document, or the
    /// item whose PR a review guide describes.
    fn commented_on(&mut self, kind: Option<&str>, id: Option<&str>, series_id: Option<&str>, pf: &Prefetch) {
        if let (Some("work_item"), Some(id)) = (kind, id) {
            self.text(" on ").item(id, pf);
            return;
        }
        if let (Some("pr_doc"), Some(id)) = (kind, id)
            && let Some((repo, branch, path)) = crate::products_design::parse_pr_doc_artifact_id(id)
        {
            let web_url = crate::audit_misc::render_design_doc_web_url(&repo, &branch, &path);
            self.text(" on ").link(
                WorkProvenanceSource::DesignDoc {
                    path: path.clone(),
                    repo_remote_url: Some(repo),
                    git_ref: Some(branch),
                    web_url: Some(web_url),
                },
                path,
            );
            return;
        }
        let guide = trigger_refs::guide_series_id(kind, id, series_id);
        if let Some(root) = guide.and_then(|series| pf.trigger_refs.guide_roots.get(series)) {
            self.text(" on the review guide of ").item(root, pf);
            return;
        }
        if let (Some(kind), Some(id)) = (kind, id) {
            self.text(&format!(" on {kind} {id}"));
        }
        if let Some(series) = series_id.filter(|series| id != Some(*series)) {
            self.text(&format!(" (comment series {series})"));
        }
    }

    /// The app formats the raw value locally; the summary carries the UTC date.
    fn date(&mut self, raw: &str) -> &mut Self {
        let date = raw
            .parse::<i64>()
            .ok()
            .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
            .map(|at| at.format("%Y-%m-%d").to_string());
        self.summary.push_str(date.as_deref().unwrap_or(raw));
        self.parts.push(WorkProvenancePart::Timestamp { value: raw.to_owned() });
        self
    }

    /// `" on PR #N"`, or nothing when the PR is unknown.
    fn on_pr(&mut self, preposition: &str, pr: &TriggerPullRequest) -> &mut Self {
        let Some((mut source, label)) = pr_source(pr.url.clone(), pr.number) else {
            return self;
        };
        if let WorkProvenanceSource::PullRequest { repo, .. } = &mut source
            && repo.is_none()
        {
            repo.clone_from(&pr.repo);
        }
        self.text(preposition).link(source, label)
    }

    /// The design doc, or the design task when no doc was recorded.
    fn design(
        &mut self,
        design_task_id: Option<&str>,
        doc: Option<&TriggerDoc>,
        pf: &Prefetch,
    ) -> Option<WorkProvenanceSource> {
        let Some(doc) = doc else {
            match design_task_id {
                Some(id) => self.item(id, pf),
                None => self.text("the project's design doc"),
            };
            return None;
        };
        let web_url = doc.repo_remote_url.as_deref().map(|repo| {
            crate::audit_misc::render_design_doc_web_url(repo, doc.git_ref.as_deref().unwrap_or("HEAD"), &doc.path)
        });
        self.link(
            WorkProvenanceSource::DesignDoc {
                path: doc.path.clone(),
                repo_remote_url: doc.repo_remote_url.clone(),
                git_ref: doc.git_ref.clone(),
                web_url,
            },
            doc.path.clone(),
        );
        // Kept as an extra source so the design task stays reachable.
        design_task_id.map(|id| work_item_source(id, pf).0)
    }

    fn build(&mut self, build: &TriggerCiBuild) {
        let label = match build.number {
            Some(number) => format!("build {number}"),
            None => "CI build".to_owned(),
        };
        self.text(" (")
            .link(
                WorkProvenanceSource::CiBuild {
                    number: build.number,
                    url: build.url.clone(),
                },
                label,
            )
            .text(")");
    }
}

fn describe(line: &mut Line, trigger: &CreationTrigger, pf: &Prefetch) {
    use CreationTrigger as T;
    match trigger {
        T::DirectRequest { actor, created_via } => {
            line.text(&format!("Requested directly by {actor} (via {created_via})"));
        }
        T::ApprovedDesignPlan {
            design_task_id,
            approved_at,
            design_doc,
            ..
        } => {
            line.text("Created from the approved plan in ");
            let task_source = line.design(Some(design_task_id), design_doc.as_ref(), pf);
            if let Some(at) = approved_at {
                line.text(" (approved ").date(at).text(")");
            }
            line.sources.extend(task_source);
        }
        T::StoredDesignPlan {
            design_task_id,
            design_doc,
            ..
        } => {
            line.text("Created from the stored plan in ");
            let task_source = line.design(Some(design_task_id), design_doc.as_ref(), pf);
            line.sources.extend(task_source);
        }
        T::DesignPlanner {
            design_task_id,
            design_doc,
            ..
        } => {
            line.text("Created by the design planner from ");
            let task_source = line.design(design_task_id.as_deref(), design_doc.as_ref(), pf);
            line.sources.extend(task_source);
        }
        T::ProjectDesignSeed { project_id } => {
            line.text("Created as the design task of project ")
                .project(project_id, pf);
        }
        T::ProjectPlanRecovery { project_id } => {
            line.text("Created to recover the missing plan of project ")
                .project(project_id, pf);
        }
        T::DesignPostmortem { project_id } => {
            line.text("Scheduled as the design postmortem of project ")
                .project(project_id, pf);
        }
        T::PostmortemFollowup { postmortem_task_id, .. } => {
            line.text("Created as a follow-up from the postmortem ")
                .item(postmortem_task_id, pf);
        }
        T::AutomationRun { automation_id } => {
            let name = pf.automations.get(automation_id).cloned();
            line.text("Created by automation ").link(
                WorkProvenanceSource::Automation {
                    automation_id: automation_id.clone(),
                    unavailable: name.is_none(),
                    name: name.clone(),
                },
                name.unwrap_or_else(|| "unavailable automation".to_owned()),
            );
        }
        T::MergeConflict { pr, .. } => {
            line.text("Created to resolve a merge conflict").on_pr(" on ", pr);
        }
        T::CiFailure { pr, build, .. } => {
            line.text("Created to fix CI failure").on_pr(" on ", pr);
            if let Some(build) = build {
                line.build(build);
            }
        }
        T::ReviewFindings { pr, post_merge, .. } => {
            let what = if *post_merge {
                "Created from post-merge review findings"
            } else {
                "Created to address PR review findings"
            };
            line.text(what).on_pr(" on ", pr);
        }
        T::ReviewScopeGate { pr, .. } => {
            line.text("Created for a review scope decision").on_pr(" on ", pr);
        }
        T::WorkerFollowupProposal {
            origin_work_item_id, ..
        } => {
            if let Some(id) = origin_work_item_id {
                line.text("Agent on ").item(id, pf).text(" proposed this");
            } else {
                line.text("Agent proposed this");
            }
        }
        T::AnsweredQuestionGroup { attention_group_id } => {
            let group = pf.trigger_refs.question_groups.get(attention_group_id);
            let label = group
                // Groups number separately from work items, so never `T<n>`.
                .and_then(|g| g.short_id.map(|n| format!("#{n}")))
                .unwrap_or_else(|| attention_group_id.clone());
            line.text(&format!("Created from answered question group {label}"));
            if let Some(group) = group {
                line.origin(group.item_id.as_deref(), group.project_id.as_deref(), pf);
            }
        }
        T::CoordinatorCandidate { candidate_id } => {
            let candidate = pf.trigger_refs.candidates.get(candidate_id);
            let name = candidate.map_or(candidate_id, |c| &c.name);
            line.text(&format!(
                "Created from accepted background coordinator candidate “{name}”"
            ));
            if let Some(candidate) = candidate {
                line.origin(candidate.item_id.as_deref(), candidate.project_id.as_deref(), pf);
            }
        }
        // `apply` keeps the line `try_assemble_gatekeeper` built for this event.
        T::GatekeeperAction { .. } => {}
        T::PreservedRevision {
            revision_id,
            chain_root_id,
        } => {
            line.text("Preserved from revision ")
                .item(revision_id, pf)
                .text(" after the pull request of ")
                .item(chain_root_id, pf)
                .text(" merged");
        }
        T::StandingMergeRequest { pr } => {
            line.text("Created to confirm a standing merge request")
                .on_pr(" for ", pr);
        }
        T::DeferredScope {
            origin_work_item_id, ..
        } => {
            line.text("Created for scope deferred by ")
                .item(origin_work_item_id, pf);
        }
        T::PrerequisiteSplit {
            step,
            origin_work_item_id,
            ..
        } => {
            let what = match step {
                TriggerSplitStep::FileLimitSplit => "Split out to keep within the file-count limit of ",
                TriggerSplitStep::Prerequisite => "Created as a prerequisite of ",
                TriggerSplitStep::Continuation => "Created to continue after the split of ",
            };
            line.text(what).item(origin_work_item_id, pf);
        }
        T::CommentFeedback {
            comment_series_id,
            artifact_kind,
            artifact_id,
        } => {
            line.text("Created from review comments").commented_on(
                artifact_kind.as_deref(),
                artifact_id.as_deref(),
                comment_series_id.as_deref(),
                pf,
            );
        }
        T::Progression {
            action,
            source_work_item_id,
        } => {
            line.text(&format!("Created by a progression {action} of "))
                .item(source_work_item_id, pf);
        }
        T::FlagCleanup { flag } => {
            line.text(&format!("Created to clean up feature flag {flag}"));
        }
        T::ExternalTrackerImport {
            tracker_kind,
            canonical_id,
            url,
        } => {
            line.text(&format!("Imported from {tracker_kind} ")).link(
                WorkProvenanceSource::ExternalTracker {
                    tracker_kind: tracker_kind.clone(),
                    canonical_id: canonical_id.clone(),
                    web_url: url.clone(),
                },
                canonical_id.clone(),
            );
        }
        T::IdeaGraduation { idea_id } => {
            let name = pf.ideas.get(idea_id).cloned();
            line.text("Graduated from idea ").link(
                WorkProvenanceSource::SplitFollowup {
                    relation: "idea_graduation".to_owned(),
                    origin_work_item_id: None,
                    origin_short_id: None,
                    origin_product_id: None,
                    origin_name: name.clone(),
                    proposal_id: None,
                    attention_id: None,
                    idea_id: Some(idea_id.clone()),
                    unavailable: name.is_none(),
                },
                name.unwrap_or_else(|| "unavailable idea".to_owned()),
            );
        }
    }
}
