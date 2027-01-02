//! What answering an operator question did, for the RPC layer.
use super::*;

/// What [`WorkDb::answer_operator_question`] did, for the RPC layer.
#[derive(Debug, bon::Builder)]
#[builder(on(String, into))]
pub struct OperatorAnswerOutcome {
    /// The answered task as it stands after the answer.
    pub item: WorkItem,
    /// Escalation closed by this dismissal; absent for an idempotent retry.
    pub dismissed_plan_escalation: Option<crate::project_plans::OpenProjectPlanEscalation>,
    /// See [`WorkDb::answer_operator_question`].
    #[builder(default)]
    pub minted_execution: bool,
    /// The prerequisite task a Yes created or linked, so the RPC layer can
    /// invalidate it alongside the answered task.
    pub prerequisite_work_item_id: Option<String>,
    /// Other tasks the answer created, changed or retired (a port revision and
    /// the conflict revision it replaced), so the RPC layer can invalidate them.
    #[builder(default)]
    pub touched_work_item_ids: Vec<String>,
    /// Executions the answer cancelled while a worker was on them. The RPC layer
    /// releases each one's pane and workspace lease after the answer commits,
    /// the same teardown `bossctl agents stop` runs.
    #[builder(default)]
    pub stopped_execution_ids: Vec<String>,
    /// The task whose ready execution the answer wants dispatched immediately,
    /// like `bossctl agents launch`: through the global dispatch pause and
    /// focus mode. Set when the answer creates work (an architectural-mismatch
    /// answer) and when it resumes a run that was admitted by an operator
    /// force launch. An ordinary resume of a normally dispatched run leaves
    /// this unset so the scheduler applies the pause.
    pub dispatch_work_item_id: Option<String>,
    /// A note for the agent running an affected task, delivered by the RPC
    /// layer after the answer commits.
    pub agent_note: Option<crate::project_plans::CorrectionAgentNote>,
    /// True when this call recorded no new answer because the same answer was
    /// already stored. Follow-on work is not started again.
    #[builder(default)]
    pub unchanged: bool,
}

impl OperatorAnswerOutcome {
    pub(crate) fn unchanged(item: WorkItem) -> Self {
        Self::builder().item(item).unchanged(true).build()
    }
}
