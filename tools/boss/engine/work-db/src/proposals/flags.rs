/// Feature flags threaded from the engine into synchronous proposal apply.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, bon::Builder)]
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
    #[builder(default)]
    pub file_count_small_overage_allowance: bool,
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
    pub fn with_bg_coordinator_followup_triage(mut self, enabled: bool) -> Self {
        self.bg_coordinator_followup_triage = enabled;
        self
    }

    #[must_use]
    pub fn with_file_count_small_overage_allowance(mut self, enabled: bool) -> Self {
        self.file_count_small_overage_allowance = enabled;
        self
    }
}
