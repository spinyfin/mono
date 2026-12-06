//! Wire and storage types for the background coordinator gatekeeper
//! (`tools/boss/docs/designs/background-coordinator-gatekeeper-for-worker-questions.md`).
//!
//! Field ordering follows `types.rs`: identity fields first, then required
//! non-`Option` fields alphabetically, then optional `Option<T>` fields
//! alphabetically.

use serde::{Deserialize, Serialize};

/// A resolution can change presentation, but cannot replace a stored answer's
/// options or bound actions. Raising a new card is a separate operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum GatekeeperResolution {
    Answer {
        /// Omit only when an audited dependency link has handled a bare blocker.
        #[serde(default)]
        answer: Option<super::proposal::OperatorAnswer>,
    },
    PushBack {
        feedback: String,
    },
    ReBrief {
        description: String,
    },
    Forward {
        text: String,
        explanation: String,
    },
    RaiseCard {
        on_item: String,
        question: Box<super::proposal::OperatorQuestion>,
        #[serde(default)]
        complete_item_on_yes: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatekeeperEventDetail {
    pub event: GatekeeperEvent,
    pub actions: Vec<GatekeeperAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatekeeperDigest {
    pub events: Vec<GatekeeperEventDetail>,
    pub notes: String,
}

/// Stable refusals for authenticated background requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperRefusal {
    EventRequired,
    SupersededByOperator,
    QuestionWithdrawn,
    Scope,
    CreationLimit,
    HumanOnly,
    InvalidResolution,
}

/// Validate rewritten cards at the wire boundary as well as in the CLI.
pub fn validate_gatekeeper_card(question: &super::proposal::OperatorQuestion) -> Result<(), String> {
    use super::proposal::OperatorAnswerType;
    question.answer_type.validate_for_creation()?;
    if question.text.trim().is_empty() || question.text.chars().count() > 500 || question.text.contains(['\n', '\r']) {
        return Err("The question must be one nonempty line of at most 500 characters.".into());
    }
    if let Some((_, message)) = crate::question_internal_id_error(question) {
        return Err(message);
    }
    let visible = format!(
        "{}\n{}",
        question.text,
        crate::explanation_user_facing_text(&question.explanation)
    );
    if let Some(phrase) = crate::owner_handoff_wording(&visible) {
        return Err(format!("The card asks the human to do coordinator work: {phrase}"));
    }
    let buttons = match &question.answer_type {
        OperatorAnswerType::MultipleChoice { choices, .. } => choices.clone(),
        OperatorAnswerType::CreatePrerequisiteTask {
            option_labels: Some(labels),
            ..
        } => {
            let (yes, no) = labels.headings();
            vec![
                yes.trim_end_matches(':').to_owned(),
                no.trim_end_matches(':').to_owned(),
            ]
        }
        OperatorAnswerType::PerItemChoice { .. } => {
            return Err("Per-item owner cards cannot be rewritten by the gatekeeper.".into());
        }
        _ => vec!["Yes".into(), "No".into()],
    };
    for button in &buttons {
        if crate::owner_voiced_label(button).is_some() || crate::owner_handoff_wording(button).is_some() {
            return Err("Button labels must describe outcomes, not a promise by the human.".into());
        }
    }
    let mut headings = vec!["Context:".to_owned()];
    headings.extend(buttons.iter().map(|button| format!("{button}:")));
    headings.push("Recommendation:".to_owned());
    let lines: Vec<_> = question.explanation.lines().map(str::trim).collect();
    let mut cursor = 0;
    for (index, heading) in headings.iter().enumerate() {
        while lines.get(cursor) == Some(&"") {
            cursor += 1;
        }
        if lines.get(cursor) != Some(&heading.as_str()) {
            return Err(format!(
                "The explanation requires a {heading} section in order, including a consequence for each button."
            ));
        }
        cursor += 1;
        let start = cursor;
        while cursor < lines.len() && !headings.iter().any(|h| h == lines[cursor]) && lines[cursor] != "Details:" {
            cursor += 1;
        }
        if !lines[start..cursor].iter().any(|line| !line.is_empty()) {
            return Err(format!("{heading} must have a consequence or explanation."));
        }
        if index + 1 == headings.len() && cursor < lines.len() && lines[cursor] != "Details:" {
            return Err("The explanation repeats a decision section.".into());
        }
    }
    Ok(())
}

/// `tasks.blocked_reason` stamped while a worker question or declared blocker
/// is held pending background coordinator evaluation. Invisible to Kanban
/// `Needs Attention` and `work.decisions`; held by `task_accepts_execution`
/// and `progression_candidates` so neither auto-dispatch nor progression races
/// the gatekeeper.
pub const BLOCKED_REASON_AWAITING_GATEKEEPER: &str = "awaiting_gatekeeper";

/// Per-execution cap on live non-terminal gatekeeper turns (`live_blocked` and
/// `effort_escalation` only).
///
/// Provisional fixture-calibrated default (`2`): calibrated from the real-table
/// fixture baseline peak of `1` live signal per execution (`worker_proposals`
/// where `kind IN ('blocked', 'effort_escalation')`) multiplied by a `2x` policy
/// margin (`1 * 2 = 2`). Verified in
/// `historical_calibration_queries_match_cap_semantics_and_policy_margins`;
/// re-run the same SQL against a read-only production snapshot before enabling
/// `background_coordinator`.
pub const DEFAULT_MAX_LIVE_GATEKEEPER_TURNS_PER_EXECUTION: u32 = 2;

/// Consecutive autonomous-resolution cap across a work item and its PR revision
/// chain since the last delivered run or human answer. The next question after
/// that many autonomous resolutions fails open.
///
/// Provisional fixture-calibrated default (`2`): calibrated from the real-table
/// fixture baseline peak of `1` consecutive question round per revision chain
/// between delivered runs (`tasks` + `operator_questions` + `work_executions` +
/// `task_status_audit`) multiplied by a `2x` policy margin (`1 * 2 = 2`).
/// Re-run the same SQL against a read-only production snapshot before enabling
/// `background_coordinator`.
pub const DEFAULT_MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS: u32 = 2;

/// Hourly storm cap per work item over a rolling [`GATEKEEPER_STORM_WINDOW_SECS`]
/// window.
///
/// Provisional fixture-calibrated default (`4`): calibrated from the real-table
/// fixture baseline peak of `2` worker signals per item in a rolling 3600s
/// window (`operator_questions` + `worker_proposals` live/declared-blocked
/// signals, including bursts straddling clock-hour boundaries) multiplied by a
/// `2x` policy margin (`2 * 2 = 4`). Re-run the same SQL against a read-only
/// production snapshot before enabling `background_coordinator`.
pub const DEFAULT_MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR: u32 = 4;

/// Rolling window (seconds) for [`DEFAULT_MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR`].
pub const GATEKEEPER_STORM_WINDOW_SECS: i64 = 60 * 60;

/// Queued deadline (seconds) before a queued gatekeeper event fails open.
///
/// Provisional fixture-calibrated default (`180`s): calibrated from the
/// real-table fixture baseline peak live-proposal decision latency of `45`s
/// (`worker_proposals.decided_at - created_at` for `blocked` /
/// `effort_escalation`) multiplied by a `4x` storm-burst serial-drain margin
/// (`45 * 4 = 180`s, matching [`DEFAULT_MAX_GATEKEEPER_EVENTS_PER_ITEM_HOUR`]).
/// Re-run against a read-only production snapshot and live-model acceptance
/// traces before enabling `background_coordinator`.
pub const DEFAULT_GATEKEEPER_QUEUED_DEADLINE_SECS: i64 = 180;

/// Evaluating deadline (seconds, measured from `created_at`) before an
/// in-flight gatekeeper evaluation fails open.
///
/// Provisional fixture-calibrated default (`300`s): calibrated from the
/// real-table fixture baseline peak question-to-answer / `task_status_audit`
/// `awaiting_operator_answer` hold latency of `150`s multiplied by a `2x`
/// policy margin (`150 * 2 = 300`s, leaving `120`s of evaluation headroom after
/// a near-deadline queue wait). Live LLM evaluation latency is not measured in
/// unit tests and must be verified during acceptance before enabling
/// `background_coordinator`.
pub const DEFAULT_GATEKEEPER_EVALUATION_DEADLINE_SECS: i64 = 300;

/// Cadence (seconds) of `gatekeeper_timeout_sweep`.
pub const GATEKEEPER_TIMEOUT_SWEEP_INTERVAL_SECS: u64 = 15;

/// What worker signal created a `gatekeeper_events` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperTriggerKind {
    OperatorQuestion,
    UnparkableQuestion,
    DeclaredBlocked,
    LiveBlocked,
    EffortEscalation,
}

impl GatekeeperTriggerKind {
    pub const ALL: &'static [Self] = &[
        Self::OperatorQuestion,
        Self::UnparkableQuestion,
        Self::DeclaredBlocked,
        Self::LiveBlocked,
        Self::EffortEscalation,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OperatorQuestion => "operator_question",
            Self::UnparkableQuestion => "unparkable_question",
            Self::DeclaredBlocked => "declared_blocked",
            Self::LiveBlocked => "live_blocked",
            Self::EffortEscalation => "effort_escalation",
        }
    }

    pub fn is_live_signal(self) -> bool {
        matches!(self, Self::LiveBlocked | Self::EffortEscalation)
    }
}

impl std::fmt::Display for GatekeeperTriggerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GatekeeperTriggerKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "operator_question" => Ok(Self::OperatorQuestion),
            "unparkable_question" => Ok(Self::UnparkableQuestion),
            "declared_blocked" => Ok(Self::DeclaredBlocked),
            "live_blocked" => Ok(Self::LiveBlocked),
            "effort_escalation" => Ok(Self::EffortEscalation),
            other => Err(format!("unknown gatekeeper trigger_kind `{other}`")),
        }
    }
}

/// Lifecycle state of a `gatekeeper_events` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperEventState {
    Queued,
    Evaluating,
    Resolved,
    Passthrough,
}

impl GatekeeperEventState {
    pub const ALL: &'static [Self] = &[Self::Queued, Self::Evaluating, Self::Resolved, Self::Passthrough];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Evaluating => "evaluating",
            Self::Resolved => "resolved",
            Self::Passthrough => "passthrough",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Evaluating)
    }

    pub fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

impl std::fmt::Display for GatekeeperEventState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GatekeeperEventState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(Self::Queued),
            "evaluating" => Ok(Self::Evaluating),
            "resolved" => Ok(Self::Resolved),
            "passthrough" => Ok(Self::Passthrough),
            other => Err(format!("unknown gatekeeper event state `{other}`")),
        }
    }
}

/// Terminal disposition of a `gatekeeper_events` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperDisposition {
    Answered,
    PushedBack,
    ReBriefed,
    Forwarded,
    RaisedCard,
    SupersededByOperator,
    SupersededByNewerEvent,
    QuestionWithdrawn,
    PassthroughUnavailable,
    PassthroughTimeout,
    PassthroughLoopCap,
    PassthroughRateLimit,
}

impl GatekeeperDisposition {
    pub const ALL: &'static [Self] = &[
        Self::Answered,
        Self::PushedBack,
        Self::ReBriefed,
        Self::Forwarded,
        Self::RaisedCard,
        Self::SupersededByOperator,
        Self::SupersededByNewerEvent,
        Self::QuestionWithdrawn,
        Self::PassthroughUnavailable,
        Self::PassthroughTimeout,
        Self::PassthroughLoopCap,
        Self::PassthroughRateLimit,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::PushedBack => "pushed_back",
            Self::ReBriefed => "re_briefed",
            Self::Forwarded => "forwarded",
            Self::RaisedCard => "raised_card",
            Self::SupersededByNewerEvent => "superseded_by_newer_event",
            Self::SupersededByOperator => "superseded_by_operator",
            Self::QuestionWithdrawn => "question_withdrawn",
            Self::PassthroughUnavailable => "passthrough_unavailable",
            Self::PassthroughTimeout => "passthrough_timeout",
            Self::PassthroughLoopCap => "passthrough_loop_cap",
            Self::PassthroughRateLimit => "passthrough_rate_limit",
        }
    }

    /// Autonomous resolution outcomes that count toward the per-item ping-pong
    /// loop cap ([`DEFAULT_MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS`]).
    pub fn is_autonomous_resolution(self) -> bool {
        matches!(self, Self::Answered | Self::PushedBack | Self::ReBriefed)
    }

    pub fn is_passthrough(self) -> bool {
        matches!(
            self,
            Self::PassthroughUnavailable
                | Self::PassthroughTimeout
                | Self::PassthroughLoopCap
                | Self::PassthroughRateLimit
        )
    }
}

impl std::fmt::Display for GatekeeperDisposition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GatekeeperDisposition {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "answered" => Ok(Self::Answered),
            "pushed_back" => Ok(Self::PushedBack),
            "re_briefed" => Ok(Self::ReBriefed),
            "forwarded" => Ok(Self::Forwarded),
            "raised_card" => Ok(Self::RaisedCard),
            "superseded_by_newer_event" => Ok(Self::SupersededByNewerEvent),
            "superseded_by_operator" => Ok(Self::SupersededByOperator),
            "question_withdrawn" => Ok(Self::QuestionWithdrawn),
            "passthrough_unavailable" => Ok(Self::PassthroughUnavailable),
            "passthrough_timeout" => Ok(Self::PassthroughTimeout),
            "passthrough_loop_cap" => Ok(Self::PassthroughLoopCap),
            "passthrough_rate_limit" => Ok(Self::PassthroughRateLimit),
            other => Err(format!("unknown gatekeeper disposition `{other}`")),
        }
    }
}

/// Engine-recorded mutation kinds in `gatekeeper_actions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatekeeperActionKind {
    ResolveEvent,
    WriteNotes,
    UpdateBrief,
    UpdateEffort,
    ProbeLiveWorker,
    StopWorker,
    RestartWorker,
    CreatePrerequisite,
    CreateFollowup,
    CreateRevision,
    AddDependency,
    ForwardCard,
    RaiseCard,
}

impl GatekeeperActionKind {
    pub const ALL: &'static [Self] = &[
        Self::ResolveEvent,
        Self::WriteNotes,
        Self::UpdateBrief,
        Self::UpdateEffort,
        Self::ProbeLiveWorker,
        Self::StopWorker,
        Self::RestartWorker,
        Self::CreatePrerequisite,
        Self::CreateFollowup,
        Self::CreateRevision,
        Self::AddDependency,
        Self::ForwardCard,
        Self::RaiseCard,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ResolveEvent => "resolve_event",
            Self::WriteNotes => "write_notes",
            Self::UpdateBrief => "update_brief",
            Self::UpdateEffort => "update_effort",
            Self::ProbeLiveWorker => "probe_live_worker",
            Self::StopWorker => "stop_worker",
            Self::RestartWorker => "restart_worker",
            Self::CreatePrerequisite => "create_prerequisite",
            Self::CreateFollowup => "create_followup",
            Self::CreateRevision => "create_revision",
            Self::AddDependency => "add_dependency",
            Self::ForwardCard => "forward_card",
            Self::RaiseCard => "raise_card",
        }
    }
}

impl std::fmt::Display for GatekeeperActionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for GatekeeperActionKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "resolve_event" => Ok(Self::ResolveEvent),
            "write_notes" => Ok(Self::WriteNotes),
            "update_brief" => Ok(Self::UpdateBrief),
            "update_effort" => Ok(Self::UpdateEffort),
            "probe_live_worker" => Ok(Self::ProbeLiveWorker),
            "stop_worker" => Ok(Self::StopWorker),
            "restart_worker" => Ok(Self::RestartWorker),
            "create_prerequisite" => Ok(Self::CreatePrerequisite),
            "create_followup" => Ok(Self::CreateFollowup),
            "create_revision" => Ok(Self::CreateRevision),
            "add_dependency" => Ok(Self::AddDependency),
            "forward_card" => Ok(Self::ForwardCard),
            "raise_card" => Ok(Self::RaiseCard),
            other => Err(format!("unknown gatekeeper action_kind `{other}`")),
        }
    }
}

/// One durable row in `gatekeeper_events`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct GatekeeperEvent {
    pub id: String,
    pub work_item_id: String,
    pub product_id: String,
    pub execution_id: String,

    pub created_at: String,
    pub original_payload_json: String,
    pub state: GatekeeperEventState,
    pub task_description_sha256: String,
    pub task_snapshot_updated_at: String,
    pub trigger_kind: GatekeeperTriggerKind,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_spawn_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<GatekeeperDisposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_question_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_question_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

/// One durable audit row in `gatekeeper_actions`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct GatekeeperAction {
    pub id: String,
    pub gatekeeper_event_id: String,

    pub action_kind: GatekeeperActionKind,
    pub created_at: String,
    pub detail_json: String,
    pub target_id: String,
}

impl GatekeeperAction {
    /// Human-readable summary of `detail_json` for CLI output and session-start
    /// briefs. Returns `None` when the payload is unparseable or has no
    /// recognized summary fields. `write_notes` reports byte length only, never
    /// the notes body.
    pub fn detail_summary(&self) -> Option<String> {
        let parsed: serde_json::Value = serde_json::from_str(&self.detail_json).ok()?;
        if self.action_kind == GatekeeperActionKind::WriteNotes {
            let bytes = parsed.get("body").and_then(serde_json::Value::as_str).map(str::len);
            return Some(match bytes {
                Some(len) => format!("updated bg_coordinator.notes ({len} bytes)"),
                None => "updated bg_coordinator.notes".to_owned(),
            });
        }
        if let Some(summary) = parsed.get("summary").and_then(serde_json::Value::as_str)
            && !summary.trim().is_empty()
        {
            return Some(summary.trim().to_owned());
        }
        if let (Some(dep), Some(prereq)) = (
            parsed.get("dependent").and_then(serde_json::Value::as_str),
            parsed.get("prerequisite").and_then(serde_json::Value::as_str),
        ) {
            return Some(format!("{dep} blocked by {prereq}"));
        }
        if let Some(created_by) = parsed.get("created_by").and_then(serde_json::Value::as_str) {
            return Some(format!("created via {created_by}"));
        }
        None
    }
}

impl GatekeeperEvent {
    /// `state` or `state/disposition` used in activity headlines.
    pub fn status_label(&self) -> String {
        match self.disposition {
            Some(disposition) => format!("{}/{disposition}", self.state),
            None => self.state.to_string(),
        }
    }

    /// Raw withdrawal reason code extracted from `decision_summary` when
    /// `disposition == Some(GatekeeperDisposition::QuestionWithdrawn)`.
    pub fn raw_withdrawn_reason(&self) -> Option<&str> {
        if self.disposition != Some(GatekeeperDisposition::QuestionWithdrawn) {
            return None;
        }
        let summary = self.decision_summary.as_deref()?.trim();
        if summary.is_empty() {
            return None;
        }
        let raw = summary
            .strip_prefix("question withdrawn:")
            .map(str::trim)
            .unwrap_or(summary);
        (!raw.is_empty()).then_some(raw)
    }

    /// Plain-language explanation of why an event's worker question was
    /// withdrawn by the engine, for Gatekeeper Digest surfaces.
    pub fn plain_withdrawn_reason(&self) -> Option<String> {
        if self.disposition != Some(GatekeeperDisposition::QuestionWithdrawn) {
            return None;
        }
        let raw = self.raw_withdrawn_reason().unwrap_or("unknown");
        let is_link_prereq = serde_json::from_str::<serde_json::Value>(&self.original_payload_json)
            .ok()
            .and_then(|v| {
                v.get("question")
                    .and_then(|q| q.get("answer_type"))
                    .or_else(|| v.get("answer_type"))
                    .and_then(|at| at.get("kind"))
                    .and_then(serde_json::Value::as_str)
                    .map(|k| k == "link_prerequisite_task")
            })
            .unwrap_or(false);
        let plain = match raw {
            "already_linked_prerequisite" | "dependency_edge" => "the task already waits on that prerequisite",
            "task_not_parkable" if is_link_prereq => "the task already waits on that prerequisite",
            "task_not_parkable" => "the task cannot hold a question in its current state",
            "restarted_without_answer" => "the worker restarted before the question was answered",
            "work_resumed" => "work on the item resumed",
            "declaration_superseded" => "the worker replaced its completion report",
            "superseded_by_newer_event" => "a newer question replaced this one",
            "superseded_by_finding_confirmation" => "replaced by a review finding decision",
            "finding_already_answered" => "the review finding was already answered",
            "progression_ladder_takeback" | "progression_takeback" => "automatic recovery took back the question",
            "canonical_withdrawn" => "the shared question was withdrawn",
            "promoted_to_canonical" => "merged into a shared question",
            "gatekeeper_replaced" => "replaced by the coordinator",
            "task_deleted" => "the task was deleted",
            "status_edited" => "the task status changed",
            "reason_edited" => "the task blocked reason changed",
            "deleted" | "missing" => "the question was removed",
            "unknown" => "the question was withdrawn",
            other => return Some(other.replace('_', " ")),
        };
        Some(plain.to_owned())
    }

    /// Human-readable outcome label for Gatekeeper Digest surfaces, e.g.
    /// `"Answered"`, `"Bypassed (timeout)"`, or `"Withdrawn: the task already waits on that prerequisite"`.
    pub fn display_outcome(&self) -> String {
        if let Some(plain) = self.plain_withdrawn_reason() {
            return format!("Withdrawn: {plain}");
        }
        match self.disposition {
            Some(GatekeeperDisposition::Answered) => "Answered".to_owned(),
            Some(GatekeeperDisposition::PushedBack) => "Pushed back".to_owned(),
            Some(GatekeeperDisposition::ReBriefed) => "Re-briefed".to_owned(),
            Some(GatekeeperDisposition::Forwarded) => "Forwarded".to_owned(),
            Some(GatekeeperDisposition::RaisedCard) => "Raised card".to_owned(),
            Some(GatekeeperDisposition::SupersededByOperator | GatekeeperDisposition::SupersededByNewerEvent) => {
                "Superseded".to_owned()
            }
            Some(GatekeeperDisposition::QuestionWithdrawn) => "Withdrawn".to_owned(),
            Some(GatekeeperDisposition::PassthroughUnavailable) => "Bypassed (unavailable)".to_owned(),
            Some(GatekeeperDisposition::PassthroughTimeout) => "Bypassed (timeout)".to_owned(),
            Some(GatekeeperDisposition::PassthroughLoopCap) => "Bypassed (loop cap)".to_owned(),
            Some(GatekeeperDisposition::PassthroughRateLimit) => "Bypassed (rate limit)".to_owned(),
            None => match self.state {
                GatekeeperEventState::Queued => "Queued".to_owned(),
                GatekeeperEventState::Evaluating => "Evaluating".to_owned(),
                GatekeeperEventState::Passthrough => "Bypassed".to_owned(),
                GatekeeperEventState::Resolved => "Resolved".to_owned(),
            },
        }
    }

    /// Timestamp used in activity headlines: resolution time when present,
    /// otherwise creation time.
    pub fn activity_timestamp(&self) -> &str {
        self.resolved_at.as_deref().unwrap_or(self.created_at.as_str())
    }
}

/// Origin label projected onto `OperatorQuestionView::provenance` by
/// `open_operator_questions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorQuestionProvenanceOrigin {
    Rewritten,
    RaisedByCoordinator,
    SupersededByNewerEvent,
    PassthroughUnavailable,
    PassthroughTimeout,
    PassthroughLoopCap,
    PassthroughRateLimit,
}

/// Verbatim worker question preserved inside `OperatorQuestionProvenance` so
/// the card's "Why?" popover can show the unrewritten text alongside the
/// coordinator's rewritten decision card.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorQuestionOriginalSnapshot {
    pub explanation: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_summary: Option<String>,
}

/// Gatekeeper provenance projected onto an open `OperatorQuestionView`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OperatorQuestionProvenance {
    pub gatekeeper_event_id: String,
    pub origin: OperatorQuestionProvenanceOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_question: Option<OperatorQuestionOriginalSnapshot>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event() -> GatekeeperEvent {
        GatekeeperEvent::builder()
            .id("gk_1")
            .work_item_id("task_1")
            .product_id("prod_1")
            .execution_id("exec_1")
            .created_at("100")
            .original_payload_json("{}")
            .state(GatekeeperEventState::Resolved)
            .disposition(GatekeeperDisposition::ReBriefed)
            .decision_summary("Repaired brief")
            .resolved_at("200")
            .task_description_sha256("sha")
            .task_snapshot_updated_at("100")
            .trigger_kind(GatekeeperTriggerKind::OperatorQuestion)
            .build()
    }

    #[test]
    fn action_detail_summary_covers_notes_summary_dependency_and_created_by() {
        let notes = GatekeeperAction::builder()
            .id("gka_1")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::WriteNotes)
            .target_id("task_1")
            .detail_json(r#"{"body":"twelve chars"}"#)
            .created_at("1")
            .build();
        assert_eq!(
            notes.detail_summary().as_deref(),
            Some("updated bg_coordinator.notes (12 bytes)")
        );

        let summary = GatekeeperAction::builder()
            .id("gka_2")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::UpdateBrief)
            .target_id("task_1")
            .detail_json(r#"{"summary":" Updated task brief "}"#)
            .created_at("1")
            .build();
        assert_eq!(summary.detail_summary().as_deref(), Some("Updated task brief"));

        let dep = GatekeeperAction::builder()
            .id("gka_3")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::AddDependency)
            .target_id("task_1")
            .detail_json(r#"{"dependent":"task_a","prerequisite":"task_b"}"#)
            .created_at("1")
            .build();
        assert_eq!(dep.detail_summary().as_deref(), Some("task_a blocked by task_b"));

        let created = GatekeeperAction::builder()
            .id("gka_4")
            .gatekeeper_event_id("gk_1")
            .action_kind(GatekeeperActionKind::CreateFollowup)
            .target_id("task_2")
            .detail_json(r#"{"created_by":"gatekeeper"}"#)
            .created_at("1")
            .build();
        assert_eq!(created.detail_summary().as_deref(), Some("created via gatekeeper"));
    }

    #[test]
    fn event_status_label_and_activity_timestamp_prefer_resolution() {
        let event = sample_event();
        assert_eq!(
            event.status_label(),
            format!("{}/{}", event.state, event.disposition.unwrap())
        );
        assert_eq!(event.activity_timestamp(), "200");

        let open = GatekeeperEvent::builder()
            .id("gk_2")
            .work_item_id("task_1")
            .product_id("prod_1")
            .execution_id("exec_1")
            .created_at("100")
            .original_payload_json("{}")
            .state(GatekeeperEventState::Evaluating)
            .task_description_sha256("sha")
            .task_snapshot_updated_at("100")
            .trigger_kind(GatekeeperTriggerKind::LiveBlocked)
            .build();
        assert_eq!(open.status_label(), open.state.to_string());
        assert_eq!(open.activity_timestamp(), "100");
    }

    #[test]
    fn question_withdrawn_is_not_passthrough_and_renders_plain_reason() {
        assert!(!GatekeeperDisposition::QuestionWithdrawn.is_passthrough());
        assert!(!GatekeeperDisposition::QuestionWithdrawn.is_autonomous_resolution());

        let link_withdrawn = GatekeeperEvent::builder()
            .id("gk_w1")
            .work_item_id("task_1")
            .product_id("prod_1")
            .execution_id("exec_1")
            .created_at("100")
            .original_payload_json(r#"{"question":{"answer_type":{"kind":"link_prerequisite_task","work_item_id":"task_p","name":"Prereq"}}}"#)
            .state(GatekeeperEventState::Resolved)
            .disposition(GatekeeperDisposition::QuestionWithdrawn)
            .decision_summary("question withdrawn: task_not_parkable")
            .resolved_at("110")
            .task_description_sha256("sha")
            .task_snapshot_updated_at("100")
            .trigger_kind(GatekeeperTriggerKind::OperatorQuestion)
            .build();
        assert_eq!(link_withdrawn.raw_withdrawn_reason(), Some("task_not_parkable"));
        assert_eq!(
            link_withdrawn.display_outcome(),
            "Withdrawn: the task already waits on that prerequisite"
        );

        let restarted = GatekeeperEvent::builder()
            .id("gk_w2")
            .work_item_id("task_1")
            .product_id("prod_1")
            .execution_id("exec_1")
            .created_at("100")
            .original_payload_json("{}")
            .state(GatekeeperEventState::Resolved)
            .disposition(GatekeeperDisposition::QuestionWithdrawn)
            .decision_summary("question withdrawn: restarted_without_answer")
            .resolved_at("110")
            .task_description_sha256("sha")
            .task_snapshot_updated_at("100")
            .trigger_kind(GatekeeperTriggerKind::OperatorQuestion)
            .build();
        assert_eq!(
            restarted.display_outcome(),
            "Withdrawn: the worker restarted before the question was answered"
        );
    }
}
