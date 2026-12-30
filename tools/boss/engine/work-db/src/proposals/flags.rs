/// Feature flags threaded from the engine into synchronous proposal apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ProposalApplyFlags {
    #[builder(default)]
    pub candidate_tasks: bool,
    #[builder(default)]
    pub pr_created_proposals_seam: bool,
    #[builder(default)]
    pub background_coordinator: bool,
    #[builder(default)]
    pub bg_coordinator_followup_triage: bool,
    #[builder(default)]
    pub auto_apply_effort_escalation: bool,
    /// Automatic worker effort application stops at `large`. A request for
    /// `max` is recorded and the run continues. Defaults on to match the
    /// registry; off restores honouring worker `max`.
    #[builder(default = true)]
    pub worker_effort_escalation_caps_at_large: bool,
    #[builder(default)]
    pub file_count_small_overage_allowance: bool,
    #[builder(default = true)]
    pub major_deferred_scope_owner_gate: bool,
    #[builder(default = true)]
    pub design_plan_completion_gate: bool,
    /// Kill switch for classified deferred-scope admission and routing.
    /// Defaults on to match the registry; off restores legacy gated follow-ups.
    #[builder(default = true)]
    pub deferred_scope_classified_routing: bool,
    /// Refuse a project plan that has no readable design doc PR, or that
    /// changes nothing since a review that returned findings.
    #[builder(default)]
    pub project_plan_submission_gate: bool,
    /// Accept a recorded mechanical-refactor file-count bypass on project-plan
    /// entries. Defaults on to match the registry; off restores over-limit
    /// rejection and ignores bypass text.
    #[builder(default = true)]
    pub planner_mechanical_refactor_file_count_bypass: bool,
    /// Description-only post-merge follow-ups may declare done without a
    /// remediation-commit outcome set. Off restores `require_complete`.
    #[builder(default = true)]
    pub post_merge_pr_metadata_followup_completion: bool,
    /// A review-outcomes report must account for each required change of a
    /// finding, not only each finding. Defaults on to match the registry.
    #[builder(default = true)]
    pub review_required_change_accounting: bool,
    /// Record a completion report refused at the submission limit, so the
    /// engine ends the run itself. Defaults on to match the registry.
    #[builder(default = true)]
    pub run_report_limit_resolution: bool,
    /// The engine is filing this report for a run at its submission limit.
    /// The caps do not apply, but only while that limit record is pending.
    #[builder(default)]
    pub engine_report_at_limit: bool,
}

impl Default for ProposalApplyFlags {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl ProposalApplyFlags {
    #[must_use]
    pub fn with_pr_created_proposals_seam(mut self, enabled: bool) -> Self {
        self.pr_created_proposals_seam = enabled;
        self
    }

    #[must_use]
    pub fn with_background_coordinator(mut self, enabled: bool) -> Self {
        self.background_coordinator = enabled;
        self
    }

    #[must_use]
    pub fn with_project_plan_submission_gate(mut self, enabled: bool) -> Self {
        self.project_plan_submission_gate = enabled;
        self
    }

    #[must_use]
    pub fn with_bg_coordinator_followup_triage(mut self, enabled: bool) -> Self {
        self.bg_coordinator_followup_triage = enabled;
        self
    }

    #[must_use]
    pub fn with_file_count_small_overage_allowance(mut self, enabled: bool) -> Self {
        self.file_count_small_overage_allowance = enabled;
        self
    }

    #[must_use]
    pub fn with_major_deferred_scope_owner_gate(mut self, enabled: bool) -> Self {
        self.major_deferred_scope_owner_gate = enabled;
        self
    }

    #[must_use]
    pub fn with_deferred_scope_classified_routing(mut self, enabled: bool) -> Self {
        self.deferred_scope_classified_routing = enabled;
        self
    }
}
