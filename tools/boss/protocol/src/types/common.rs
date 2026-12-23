//! Shared defaults, helpers, and small vocabulary types used across the
//! other `types` submodules: status/effort/actor enums, `created_via`
//! constants, and the serde default helpers.

use serde::{Deserialize, Serialize};

/// Maximum length of a single free-form work-item tag, in Unicode scalar
/// values (Rust `char`s). Matches the kanban chip's truncation point so a
/// tag that survives the write path still fits the card without stretching
/// the column. Longer values are rejected at the engine write boundary.
pub const WORK_ITEM_TAG_MAX_LEN: usize = 24;

/// Maximum number of free-form tags on a single work item. Beyond this the
/// card would grow or overflow unboundedly; the write path rejects a final
/// set larger than this after set/add/remove are applied.
pub const WORK_ITEM_TAG_MAX_COUNT: usize = 5;

/// Report-facing value for a driver that genuinely has no reasoning-effort
/// knob. The persisted `effort_value` stays NULL; `no_effort_knob` in
/// `effort_source` distinguishes this from an unknown historical row.
pub const REPORTED_EFFORT_NONE: &str = "none";
/// Persisted provenance value for a driver without a reasoning-effort knob.
pub const EFFORT_SOURCE_NO_KNOB: &str = "no_effort_knob";

/// Report projection of a launch-time effort value. `Some("none")` is an
/// explicit, known no-knob state; `None` remains unknown. Never infer a value
/// from the work item's size label.
pub fn reported_effort_value(value: Option<&str>, source: Option<&str>) -> Option<String> {
    match value.filter(|value| !value.is_empty()) {
        Some(value) => Some(value.to_owned()),
        None if source == Some(EFFORT_SOURCE_NO_KNOB) => Some(REPORTED_EFFORT_NONE.to_owned()),
        None => None,
    }
}

/// Which naming strategy to use for worker branches pushed to this
/// product's repo. The execution-id suffix is always appended for
/// uniqueness; only the leading prefix component varies.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BranchNaming {
    /// Engine default: `boss/exec_<id>`. Clearly identifies Boss-authored
    /// branches; unwanted in repos with strict per-developer prefix rules.
    #[default]
    BossExecPrefix,
    /// Replace the leading prefix with a short opaque hash so the branch
    /// name gives no hint of its Boss origin while remaining unique by
    /// construction.
    OpaqueHash,
    /// Use `<prefix>exec_<id>` instead of `boss/exec_<id>`. Satisfies
    /// orgs that enforce per-developer branch prefixes (e.g. `bduff/`).
    CustomPrefix { prefix: String },
}

/// Allowed values for `tasks.effort_level`. Per design §"Naming" /
/// §Q1: `trivial | small | medium | large | max`. Stored as TEXT
/// in SQLite (no `CHECK` constraint), validated in code by
/// [`EffortLevel::from_str`].
///
/// `max` is the human-only escape hatch: the coordinator's
/// heuristic never emits it; humans set it via `--effort max` when
/// they want Claude's maximum reasoning depth regardless of what
/// the scope markers suggest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffortLevel {
    Trivial,
    Small,
    Medium,
    Large,
    Max,
}

impl EffortLevel {
    pub const ALL: &'static [EffortLevel] = &[
        EffortLevel::Trivial,
        EffortLevel::Small,
        EffortLevel::Medium,
        EffortLevel::Large,
        EffortLevel::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            EffortLevel::Trivial => "trivial",
            EffortLevel::Small => "small",
            EffortLevel::Medium => "medium",
            EffortLevel::Large => "large",
            EffortLevel::Max => "max",
        }
    }
}

impl std::fmt::Display for EffortLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EffortLevel {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "trivial" => Ok(EffortLevel::Trivial),
            "small" => Ok(EffortLevel::Small),
            "medium" => Ok(EffortLevel::Medium),
            "large" => Ok(EffortLevel::Large),
            "max" => Ok(EffortLevel::Max),
            other => Err(format!(
                "unknown effort level `{other}`; expected one of: trivial, small, medium, large, max"
            )),
        }
    }
}

/// Allowed values for `tasks.reasoning` — the **capability** signal, which is
/// deliberately independent of [`EffortLevel`] (the **size** signal).
///
/// Effort answers "how big is this job?" (how long, how many files, how many
/// subsystems). Reasoning answers "what kind of thinking does it need?".
/// Conflating them means the only way to get a stronger model onto a small
/// investigate-and-fix chore is to inflate its effort level, which lies about
/// the size and distorts scheduling, timeouts, and effort-based reporting.
///
/// Sonnet is the right tier for well-articulated coding work; Opus is worth
/// paying for when the worker has to diagnose or design before it edits. This
/// enum names that distinction so the model choice is a property of the row
/// rather than a side effect of its size.
///
/// Stored as TEXT in SQLite (no `CHECK` constraint), validated in code by
/// [`ReasoningMode::from_str`]. A `NULL` column is **not** this enum's
/// business: it means "never classified", and the dispatcher falls through to
/// its pre-existing effort-table behaviour for those rows. See
/// `boss_engine_effort::resolve_spawn_config` for the precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningMode {
    /// Well-articulated coding work: the brief already says what to change,
    /// and the job is to execute it correctly. Dispatches to the driver's
    /// standard tier (Sonnet on Claude) **regardless of how big the job is**
    /// — a genuinely mechanical `large` row belongs here.
    Standard,
    /// Investigation-shaped work: the worker has to diagnose, design, or root
    /// cause something before it can decide what to change. Dispatches to the
    /// driver's investigation tier (Opus on Claude) **regardless of how small
    /// the job is** — a one-file `small` chore that first has to work out why
    /// a state transition never fires belongs here.
    Investigation,
}

impl ReasoningMode {
    pub const ALL: &'static [ReasoningMode] = &[ReasoningMode::Standard, ReasoningMode::Investigation];

    pub fn as_str(self) -> &'static str {
        match self {
            ReasoningMode::Standard => "standard",
            ReasoningMode::Investigation => "investigation",
        }
    }
}

impl std::fmt::Display for ReasoningMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReasoningMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "standard" => Ok(ReasoningMode::Standard),
            "investigation" => Ok(ReasoningMode::Investigation),
            other => Err(format!(
                "unknown reasoning mode `{other}`; expected one of: standard, investigation"
            )),
        }
    }
}

/// Display-safe GitHub OAuth auth state pushed from the engine to the UI.
/// The token itself is never included — only fields safe to render.
///
/// Matches the state machine in the OAuth device-flow design (§3):
/// `Disconnected → RequestingCode → PendingUserAuth → Authorized/Expired/Denied/Error`
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GitHubAuthStateDto {
    /// No stored token; no flow in progress.
    Disconnected,
    /// Device code is being requested from GitHub's `/login/device/code`.
    RequestingCode,
    /// Device code obtained. The user must type `user_code` at
    /// `verification_uri` (or `verification_uri_complete` if present) to
    /// authorize. The engine is polling.
    PendingUserAuth {
        user_code: String,
        verification_uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verification_uri_complete: Option<String>,
        /// Unix epoch seconds when the device code expires.
        expires_at: i64,
        interval_seconds: u32,
    },
    /// Token obtained, validated, and stored. `granted_scopes` is what
    /// GitHub actually granted (may differ from what was requested).
    Authorized {
        login: String,
        granted_scopes: Vec<String>,
        org_state: OrgAuthState,
    },
    /// The device code expired before the user completed authorization.
    /// The user must restart the flow.
    Expired,
    /// The user denied the authorization request in the browser.
    Denied,
    /// A non-recoverable error occurred during the flow.
    Error { message: String },
}

/// Sub-state of `GitHubAuthStateDto::Authorized` that reflects whether the
/// stored token can actually reach private org resources. A valid user token
/// may still be blocked by org approval or SAML SSO requirements.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OrgAuthState {
    /// Token can read the org's private resources. Sync should work.
    Ok,
    /// The OAuth App has not yet been approved by an org owner. Sync
    /// against private org resources will fail. `request_url` is the
    /// org-owner approval / request page.
    NeedsOrgApproval { request_url: String },
    /// The token requires SAML SSO authorization for the org. `sso_url`
    /// is the SSO authorization URL from GitHub's `X-GitHub-SSO` header.
    NeedsSso { sso_url: String },
    /// Org auth state could not be determined (probe failed for an
    /// unexpected reason). Sync may or may not work.
    Unknown,
}

// ---------------------------------------------------------------------------
// Editorial controls (editorial-controls-for-agent-authored-prs-and-github-comments.md)
// ---------------------------------------------------------------------------

/// What the editorial hook does when a redaction pattern matches: rewrite
/// the matched substring in place, or block the `gh` invocation entirely.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RedactionKind {
    /// Replace the match with `RedactionRule::replacement`.
    #[default]
    Rewrite,
    /// Reject the `gh` invocation outright with an actionable message.
    Block,
}

/// One user-configured redaction rule applied to `gh pr|issue` bodies.
/// `pattern` is a regex (Rust `regex` crate syntax); `replacement` is
/// substituted for every match when `kind = Rewrite` and ignored when
/// `kind = Block`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactionRule {
    #[serde(default)]
    pub kind: RedactionKind,

    pub pattern: String,
    pub replacement: String,
}

/// Role/origin of a rendered transcript segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentRole {
    User,
    Assistant,
    Thinking,
    Tool,
    System,
}

pub(crate) fn default_true() -> bool {
    true
}

pub fn default_priority() -> String {
    "medium".to_owned()
}

pub fn default_human_actor() -> String {
    "human".to_owned()
}

/// A status change made by a human operator through the CLI or macOS app,
/// or by any peer whose process ancestry doesn't match the Boss-session pid.
pub const LAST_STATUS_ACTOR_HUMAN: &str = "human";
/// A status change whose caller's process ancestry traces back to the
/// registered Boss-coordinator session (the libghostty pane where the
/// Boss Claude Code instance runs as coordinator).
pub const LAST_STATUS_ACTOR_BOSS: &str = "boss";
/// A status change made directly by the engine (auto-block, dep-unblock,
/// merge poller, CI watch, etc.) — never comes from a peer RPC call.
pub const LAST_STATUS_ACTOR_ENGINE: &str = "engine";
/// A status change made by Boothby, the autonomous groundskeeper, during
/// a maintenance pass (closing a stale task, archiving an empty project,
/// unwedging stuck work). Like `'human'` and `'boss'` — and unlike
/// `'engine'` — a Boothby status change is a *deliberate* decision about
/// one row, not a cascade the engine may silently reverse. See
/// [`StatusActor::is_engine_cascade`] for the consumer-facing rule.
///
/// Boothby never arrives over the peer-RPC path (`resolve_status_actor`
/// only ever resolves `'boss'` or `'human'`); it is engine-internal and
/// passes this literal to `update_work_item_as_actor` directly.
pub const LAST_STATUS_ACTOR_BOOTHBY: &str = "boothby";
/// Scoped autonomous progression decisions are not reversible engine cascades.
pub const LAST_STATUS_ACTOR_PROGRESSION: &str = "progression";

/// The `last_status_actor` vocabulary as a closed set.
///
/// The column is TEXT and every write path stamps one of the
/// `LAST_STATUS_ACTOR_*` literals, so this enum is a *view* over that
/// vocabulary rather than the storage type. Consumers that have to make
/// a real decision about who touched a row should [`FromStr`]-parse the
/// stored value and `match` exhaustively, so that adding a fifth actor
/// is a compile error at each such site instead of silently falling into
/// whichever branch happened to be the default.
///
/// There is deliberately no `Unknown` variant: a value outside this set
/// means a write site invented an actor, which is a bug to fix there and
/// not a case every consumer should be forced to branch on. `from_str`
/// returns `Err` for those, and callers decide — today the only decision
/// site treats an unparseable actor exactly as the pre-enum `== "engine"`
/// string compare did (not engine-owned, so hands off).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusActor {
    Human,
    Boss,
    Engine,
    Boothby,
    Progression,
    #[serde(rename = "bg_coordinator")]
    BgCoordinator,
}

impl StatusActor {
    pub const ALL: &'static [StatusActor] = &[
        StatusActor::Human,
        StatusActor::Boss,
        StatusActor::Engine,
        StatusActor::Boothby,
        StatusActor::Progression,
        StatusActor::BgCoordinator,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            StatusActor::Human => LAST_STATUS_ACTOR_HUMAN,
            StatusActor::Boss => LAST_STATUS_ACTOR_BOSS,
            StatusActor::Engine => LAST_STATUS_ACTOR_ENGINE,
            StatusActor::Boothby => LAST_STATUS_ACTOR_BOOTHBY,
            StatusActor::Progression => LAST_STATUS_ACTOR_PROGRESSION,
            StatusActor::BgCoordinator => "bg_coordinator",
        }
    }

    /// True only for `'engine'`: the row's current status was written by
    /// one of the engine's own cascades (dependency auto-block, merge
    /// poller, CI watch), which therefore also owns reversing it.
    ///
    /// This is the single rule behind every actor check in the engine and
    /// the macOS app, stated once so the next actor added has to answer
    /// the question explicitly rather than inherit an answer.
    ///
    /// `Boothby` sits on the `false` side with `Human` and `Boss`. Boothby
    /// is autonomous, but its writes are per-row judgements ("this task is
    /// stale, close it"), not cascade bookkeeping — so the dep-unblock
    /// sweep must leave a Boothby-touched row alone exactly as it leaves a
    /// human's alone. Note this branch is unreachable for the auto-block
    /// path regardless: `write_engine_status` hardcodes `'engine'`, so a
    /// cascade-owned block can never carry any other actor.
    pub fn is_engine_cascade(self) -> bool {
        match self {
            StatusActor::Engine => true,
            StatusActor::Human
            | StatusActor::Boss
            | StatusActor::Boothby
            | StatusActor::Progression
            | StatusActor::BgCoordinator => false,
        }
    }
}

impl std::fmt::Display for StatusActor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for StatusActor {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            LAST_STATUS_ACTOR_HUMAN => Ok(StatusActor::Human),
            LAST_STATUS_ACTOR_BOSS => Ok(StatusActor::Boss),
            LAST_STATUS_ACTOR_ENGINE => Ok(StatusActor::Engine),
            LAST_STATUS_ACTOR_BOOTHBY => Ok(StatusActor::Boothby),
            LAST_STATUS_ACTOR_PROGRESSION => Ok(StatusActor::Progression),
            "bg_coordinator" => Ok(StatusActor::BgCoordinator),
            other => Err(format!(
                "unknown status actor `{other}`; expected one of: human, boss, engine, boothby, progression, bg_coordinator"
            )),
        }
    }
}

/// Canonical "I don't know where this came from" stamp. Applied by
/// the migration to existing rows and by the engine's last-resort
/// fallback when a caller omits the field. Fresh writes from any
/// documented surface (`cli`, `bossctl`, `mac_app`, `engine_auto`)
/// must carry their own value.
pub fn default_unknown_created_via() -> String {
    CREATED_VIA_UNKNOWN.to_owned()
}

pub const CREATED_VIA_CLI: &str = "cli";
pub const CREATED_VIA_BOSSCTL: &str = "bossctl";
pub const CREATED_VIA_MAC_APP: &str = "mac_app";
/// Human-confirmed flag cleanup chores; the suffix is the canonical flag or
/// experiment key, used to recognize an open cleanup after title edits.
pub const CREATED_VIA_FLAG_CLEANUP_PREFIX: &str = "feature-flag-cleanup:";
pub const CREATED_VIA_ENGINE_AUTO: &str = "engine_auto";
/// A design task seeded by `boss project plan` to recover a missing project
/// plan. It dispatches on its own, outside the project's ordinal chain.
pub const CREATED_VIA_PLAN_RECOVERY: &str = "project_plan_recovery";
pub const CREATED_VIA_EXTERNAL_TRACKER_SYNC: &str = "external_tracker_sync";
pub const CREATED_VIA_UNKNOWN: &str = "unknown";
/// Prefix for engine-triggered revisions spawned by the merge-conflict
/// watcher: `merge-conflict:<conflict_resolutions.id>`. The attempt id is
/// the back-pointer; `(repo, pr#)` is recoverable from the chain root.
/// Design: `tools/boss/docs/designs/unify-pr-remediation-on-revisions.md` Q2.
pub const CREATED_VIA_MERGE_CONFLICT_PREFIX: &str = "merge-conflict:";
/// Prefix for engine-triggered revisions spawned by the CI-failure watcher:
/// `ci-fix:<ci_remediations.id>`. Mirrors `CREATED_VIA_MERGE_CONFLICT_PREFIX`.
pub const CREATED_VIA_CI_FIX_PREFIX: &str = "ci-fix:";
/// Prefix for engine-triggered revisions spawned by the automated PR reviewer:
/// `pr_review:<pr_review_execution_id>`.
pub const CREATED_VIA_PR_REVIEW_PREFIX: &str = "pr_review:";
/// Sub-prefix of [`CREATED_VIA_PR_REVIEW_PREFIX`] for a follow-up minted from
/// a `PostMerge` review batch: `pr_review:post_merge:<proposal_id>`. Still
/// matches every `starts_with(CREATED_VIA_PR_REVIEW_PREFIX)` check (dispatch
/// classification, moot-revision detection, the `pr_review` GLOB in
/// `executions_runs.rs`, …), so this is purely additive durable provenance —
/// it lets `followup_kind_label` give the worker-facing PR-body backlink a
/// post-merge-specific label instead of the generic "review findings" one.
pub const CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX: &str = "pr_review:post_merge:";
/// Engine-triggered work spawned by actioning an attention group
/// (`ActionAttentionGroup`): the revision / design task produced from a
/// question group, or the batch of tasks/chores produced from a followup
/// group. Design: `tools/boss/docs/designs/attentions.md`.
pub const CREATED_VIA_ATTENTION: &str = "attention";
/// Answer recovery for a blocked conflict revision. The suffix is the original
/// conflict revision's task id, whose writer-exclusion ordering is inherited.
pub const CREATED_VIA_CONFLICT_RECOVERY_PREFIX: &str = "attention_conflict_recovery:";
/// Prefix for the revision/chore spawned by `CommentsReviseDoc`:
/// `doc-comment:<artifact_kind>:<artifact_id>`. Design:
/// `tools/boss/docs/designs/comment-triggered-document-revisions.md`
/// §"Association model".
pub const CREATED_VIA_DOC_COMMENT_PREFIX: &str = "doc-comment:";
/// Prefix for the same-PR revision spawned by guide **Revise PR**:
/// `guide-comment:<series_id>`. Distinct from `doc-comment:` so the
/// revision prompt can attach implementation/test directives without
/// changing document-comment chores.
pub const CREATED_VIA_GUIDE_COMMENT_PREFIX: &str = "guide-comment:";
/// Prefix for work Boothby files during a maintenance pass:
/// `boothby:<boothby_passes.id>`. The pass id is the back-pointer — every
/// row Boothby touched in that pass is recoverable from `boothby_actions`,
/// which carries the pre/post images needed to undo it.
pub const CREATED_VIA_BOOTHBY_PREFIX: &str = "boothby:";
/// Prefix for work a progression run created for a stuck item (a revision, a
/// precursor chore, or the execution a `redispatch` minted):
/// `progression:<progression execution id>`. The execution id is the
/// back-pointer; the create budget, the redispatch bound and the churn guard
/// all count work by this stamp. Cooldown early-end joins on this exact
/// stamp, and also on [`CREATED_VIA_PROGRESSION_REBASE_PREFIX`] for rebase
/// replacements (`progression:rebase:<execution id>`).
pub const CREATED_VIA_PROGRESSION_PREFIX: &str = "progression:";
/// Automatic rebase replacements: `progression:rebase:<progression execution id>`.
/// Sub-prefix of [`CREATED_VIA_PROGRESSION_PREFIX`] so budget and GLOB checks
/// still match. Distinct so conflict writer ordering can recognise a
/// replacement at insert time; cooldown early-end matches both stamps.
pub const CREATED_VIA_PROGRESSION_REBASE_PREFIX: &str = "progression:rebase:";
/// Title prefix of the fix revision a progression `revise` verb mints. The
/// stamp alone does not say which verb minted a row, so
/// [`created_via_origin`] reads this too.
pub const PROGRESSION_UNSTICK_TITLE_PREFIX: &str = "Unstick: ";
/// Title prefix of the revision that restarts work on a blocked item's PR.
pub const PROGRESSION_RESTART_TITLE_PREFIX: &str = "Restart: ";
/// Execution minted by revision reconcile when an open revision has no live
/// attempt. Overwritten by an owner or board start; a reused row that already
/// carries progression provenance keeps that stamp.
pub const CREATED_VIA_ENGINE_REVISION_RECONCILE: &str = "engine:revision-reconcile";
/// Execution started by an explicit owner or board launch. Written only when
/// the row has no provenance or still carries
/// [`CREATED_VIA_ENGINE_REVISION_RECONCILE`], so a reused progression-stamped
/// pending row keeps the stamp the redispatch bound and churn guard count by.
/// That owner start is also recorded on `work_executions.owner_started_at` so
/// progression supersede can refuse it without overwriting the stamp.
pub const CREATED_VIA_EXPLICIT_START: &str = "explicit-start";
/// Task-provenance prefixes the engine and progression may supersede: never
/// owner-started work, including `attention` and `attention_conflict_recovery:`.
pub const AUTOMATIC_REVISION_PREFIXES: &[&str] = &[
    CREATED_VIA_PROGRESSION_PREFIX,
    CREATED_VIA_MERGE_CONFLICT_PREFIX,
    CREATED_VIA_CI_FIX_PREFIX,
    CREATED_VIA_PR_REVIEW_PREFIX,
];
/// Stamp for work items created by an audited background coordinator mutation.
pub const CREATED_VIA_BG_COORDINATOR: &str = "bg_coordinator";
/// Stamp for Boss defect chores filed by the background coordinator.
pub const CREATED_VIA_BG_COORDINATOR_BOSS_BUG: &str = "bg_coordinator:boss_bug";
/// Prefix for tasks/chores created when the unattended background coordinator
/// automatically accepts a worker follow-up proposal:
/// `bg_coordinator:followup_proposal:<proposal_or_attention_id>`.
pub const CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX: &str = "bg_coordinator:followup_proposal:";
/// Prefix for decision-card items raised when the unattended background
/// coordinator forwards a worker follow-up proposal to the human for a
/// judgment call: `bg_coordinator:followup_card:<proposal_or_attention_id>`.
pub const CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX: &str = "bg_coordinator:followup_card:";
/// Prefix for the chore produced by graduating an idea to a chore
/// (`FrontendRequest::GraduateIdea`): `idea-graduation:<ideas.id>`. The
/// idea id is the back-pointer; graduating to a project has no equivalent
/// stamp (`CreateProjectInput` carries no `created_via`) — that direction
/// is recoverable from the idea's own `graduated_to_id` instead.
pub const CREATED_VIA_IDEA_GRADUATION_PREFIX: &str = "idea-graduation:";
/// Prefix for an engine-owned follow-up work item created immediately from a
/// declared deferred scope
/// (`deferred-scope:<origin_root_id>:<source_work_item_id>:<execution_id>:<provenance_id>`).
pub const CREATED_VIA_DEFERRED_SCOPE_PREFIX: &str = "deferred-scope:";
/// Prefix for tasks/chores created by accepting a stored work candidate:
/// `candidate:<candidate_tasks.id>`.
pub const CREATED_VIA_CANDIDATE_PREFIX: &str = "candidate:";

/// Documented `created_via` values. The engine canonicalises caller-
/// supplied strings against this set; values outside it are stored
/// as-is but logged so we can spot undocumented sources sneaking in.
pub const KNOWN_CREATED_VIA: &[&str] = &[
    CREATED_VIA_CLI,
    CREATED_VIA_BOSSCTL,
    CREATED_VIA_MAC_APP,
    CREATED_VIA_ENGINE_AUTO,
    CREATED_VIA_PLAN_RECOVERY,
    CREATED_VIA_EXTERNAL_TRACKER_SYNC,
    CREATED_VIA_ATTENTION,
    CREATED_VIA_BG_COORDINATOR,
    CREATED_VIA_BG_COORDINATOR_BOSS_BUG,
    CREATED_VIA_UNKNOWN,
];

/// Documented `created_via` prefixes. Longer, more specific prefixes come
/// before the shorter prefix they extend so [`created_via_origin`] reports the
/// most specific origin.
const KNOWN_CREATED_VIA_PREFIXES: &[&str] = &[
    CREATED_VIA_PROGRESSION_REBASE_PREFIX,
    CREATED_VIA_PROGRESSION_PREFIX,
    CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
    CREATED_VIA_PR_REVIEW_PREFIX,
    CREATED_VIA_BG_FOLLOWUP_PROPOSAL_PREFIX,
    CREATED_VIA_BG_FOLLOWUP_CARD_PREFIX,
    CREATED_VIA_FLAG_CLEANUP_PREFIX,
    CREATED_VIA_CONFLICT_RECOVERY_PREFIX,
    CREATED_VIA_MERGE_CONFLICT_PREFIX,
    CREATED_VIA_CI_FIX_PREFIX,
    CREATED_VIA_DOC_COMMENT_PREFIX,
    CREATED_VIA_GUIDE_COMMENT_PREFIX,
    CREATED_VIA_BOOTHBY_PREFIX,
    CREATED_VIA_IDEA_GRADUATION_PREFIX,
    CREATED_VIA_DEFERRED_SCOPE_PREFIX,
    CREATED_VIA_CANDIDATE_PREFIX,
    "pr-comment:",
];

/// `true` when `value` is one of the documented `created_via` strings
/// or matches a documented prefix pattern (`merge-conflict:*`,
/// `ci-fix:*`, `pr-comment:*`, `doc-comment:*`, `guide-comment:*`,
/// `boothby:*`). Engine writes for unknown values still go through, but
/// a warning is logged at the insert site.
pub fn is_known_created_via(value: &str) -> bool {
    KNOWN_CREATED_VIA.contains(&value)
        || KNOWN_CREATED_VIA_PREFIXES
            .iter()
            .any(|prefix| value.starts_with(prefix))
}

/// The origin family of a `created_via` stamp: the stamp with its trailing
/// back-pointer id removed, so `ci-fix:crm_abc` and `ci-fix:crm_def` both read
/// `ci-fix` and the value set stays small enough to group by. A missing or
/// empty stamp is [`CREATED_VIA_UNKNOWN`]; a stamp outside the documented
/// vocabulary is `other`.
///
/// A `progression:` stamp is shared by several engine verbs, so for those rows
/// the engine-written `title` separates `progression:unstick` and
/// `progression:restart` from the rest (`progression`).
pub fn created_via_origin(created_via: Option<&str>, title: &str) -> &'static str {
    let Some(value) = created_via.filter(|value| !value.is_empty()) else {
        return CREATED_VIA_UNKNOWN;
    };
    let exact = KNOWN_CREATED_VIA
        .iter()
        .chain(&[CREATED_VIA_ENGINE_REVISION_RECONCILE, CREATED_VIA_EXPLICIT_START])
        .find(|known| **known == value);
    if let Some(known) = exact {
        return known;
    }
    let Some(prefix) = KNOWN_CREATED_VIA_PREFIXES
        .iter()
        .find(|prefix| value.starts_with(**prefix))
    else {
        return "other";
    };
    if *prefix == CREATED_VIA_PROGRESSION_PREFIX {
        if title.starts_with(PROGRESSION_UNSTICK_TITLE_PREFIX) {
            return "progression:unstick";
        }
        if title.starts_with(PROGRESSION_RESTART_TITLE_PREFIX) {
            return "progression:restart";
        }
    }
    prefix.trim_end_matches(':')
}

/// Operator-facing short-id string (`"T2344"`) for a task/chore short id —
/// never the canonical `task_*` id, which is an internal implementation
/// detail. Returns `None` when the row lacks a short id so each caller can
/// apply its own fallback (a generic label, the canonical id, an empty
/// string, …); use [`Task::short_label`] for the "a task" fallback.
pub fn short_id_label(short_id: Option<i64>) -> Option<String> {
    short_id.map(|n| format!("T{n}"))
}

pub(crate) fn is_false(b: &bool) -> bool {
    !b
}

/// How strictly the product's `.github/PULL_REQUEST_TEMPLATE.md`
/// conformance is enforced on PR bodies.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TemplatePolicy {
    /// No template enforcement — worker writes whatever it likes (today's
    /// default behaviour).
    #[default]
    Off,
    /// Inject the template as guidance in the worker prompt, but do not
    /// block a non-conforming PR body.
    Advise,
    /// Block `gh pr create` / `gh pr edit` calls whose body does not
    /// contain the mandatory template sections.
    Enforce,
}

/// Whether the worker should append an AI co-author trailer to commit
/// messages.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TrailerPolicy {
    /// Engine default: the worker follows whatever its CLAUDE.md says
    /// (today that means appending `Co-Authored-By: Claude …`).
    #[default]
    Default,
    /// Strip any AI co-author trailer before the worker calls `git
    /// commit`. The worker is also instructed not to add it.
    NoAiTrailer,
}

/// One rendered transcript segment, as returned by `executions.transcript`.
///
/// Structured for lazy per-segment rendering in the UI: each segment maps to
/// one JSONL event (user turn, assistant turn, tool call, tool result, …) and
/// carries its own markdown body so the renderer builds ASTs one at a time.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct TranscriptSegment {
    #[builder(default)]
    pub collapsible: bool,

    #[builder(default)]
    pub default_collapsed: bool,

    /// Short human-readable label (e.g. `"User"`, `"⚙ Bash"`, `"↳ result"`).
    pub label: String,

    /// Rendered markdown body for this segment.
    pub markdown: String,

    pub role: SegmentRole,
    pub seq: u64,
    pub model: Option<String>,
    pub timestamp: Option<String>,
    pub truncated: Option<TruncationInfo>,
}

/// Set when a tool result was truncated by the renderer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncationInfo {
    pub shown_bytes: usize,
    pub total_bytes: usize,
}

/// A required, non-empty explanation for why something was paused.
///
/// The only way to construct one is [`PauseReason::new`], which rejects
/// empty/whitespace-only input — so simply holding a `PauseReason` value is
/// proof that a real reason was supplied. `ExecutionCoordinator`'s pause
/// APIs (`boss_engine`) take this type rather than a bare `String` or
/// `Option<String>` specifically so a pause can never be entered without
/// one: see the incident this exists to prevent, where dispatch was found
/// paused with no record of who paused it or why.
///
/// The wire protocol (`FrontendRequest::SetDispatchPaused`/
/// `SetAutomationPaused`, and the `*StateResult` events) deliberately keeps
/// this as a bare `Option<String>` rather than `Option<PauseReason>`: the
/// handler validates it explicitly and replies with
/// [`crate::FrontendEvent::WorkError`] on an empty/whitespace reason, which
/// gives a normal application-level error a client can display, instead of
/// a frame-level deserialization failure. `Serialize`/`Deserialize` are
/// still derived here so the type can be used directly wherever an
/// internal (non-wire) API wants the same enforced-non-empty guarantee.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PauseReason(String);

impl PauseReason {
    /// Trims `reason` and rejects it if that leaves nothing behind.
    pub fn new(reason: impl Into<String>) -> Result<Self, PauseReasonError> {
        let trimmed = reason.into();
        let trimmed = trimmed.trim();
        if trimmed.is_empty() {
            Err(PauseReasonError::Empty)
        } else {
            Ok(Self(trimmed.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PauseReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for PauseReason {
    type Error = PauseReasonError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<PauseReason> for String {
    fn from(value: PauseReason) -> Self {
        value.0
    }
}

/// Why [`PauseReason::new`] rejected an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PauseReasonError {
    #[error("pause reason must not be empty")]
    Empty,
}

/// What a dispatch pause holds — chosen by the operator, separately from
/// *who* paused (the engine's `DispatchPauseOrigin`), so the two stay
/// independently visible.
///
/// An absent scope on the wire means [`Self::NewWork`], the long-standing
/// default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchPauseScope {
    /// New work is held; `pr_review` and review-guide executions are exempt
    /// and keep dispatching — a review is the lifecycle of a change already
    /// in flight, not new work.
    #[default]
    NewWork,
    /// Every pool is held, PR reviews and review guides included. For use
    /// when the spawn path itself is suspect, so dispatching anything — a
    /// review included — would just burn an attempt against it.
    AllSpawns,
}

impl DispatchPauseScope {
    /// Stable string persisted to `state.db` and printed by `bossctl`.
    pub fn as_str(self) -> &'static str {
        match self {
            DispatchPauseScope::NewWork => "new_work",
            DispatchPauseScope::AllSpawns => "all_spawns",
        }
    }

    /// Parse a persisted value. `None` (never recorded) is the caller's
    /// decision; an unrecognised value restores as the **stricter**
    /// [`Self::AllSpawns`], because restoring an unknown scope as the more
    /// permissive one could resume spawning into a path the operator held.
    pub fn from_persisted(value: &str) -> Self {
        match value {
            "new_work" => DispatchPauseScope::NewWork,
            _ => DispatchPauseScope::AllSpawns,
        }
    }

    /// Whether this scope holds `pr_review` / review-guide executions.
    pub fn holds_reviews(self) -> bool {
        self == DispatchPauseScope::AllSpawns
    }
}

#[cfg(test)]
mod pause_scope_tests {
    use super::*;

    #[test]
    fn persisted_round_trip_and_unknown_is_stricter() {
        for scope in [DispatchPauseScope::NewWork, DispatchPauseScope::AllSpawns] {
            assert_eq!(DispatchPauseScope::from_persisted(scope.as_str()), scope);
        }
        assert_eq!(
            DispatchPauseScope::from_persisted("something_new"),
            DispatchPauseScope::AllSpawns
        );
        assert_eq!(DispatchPauseScope::from_persisted(""), DispatchPauseScope::AllSpawns);
    }

    #[test]
    fn serde_uses_snake_case_names_matching_as_str() {
        for scope in [DispatchPauseScope::NewWork, DispatchPauseScope::AllSpawns] {
            assert_eq!(
                serde_json::to_string(&scope).unwrap(),
                format!("\"{}\"", scope.as_str())
            );
        }
    }
}

#[cfg(test)]
mod effort_reporting_tests {
    use super::*;

    #[test]
    fn no_effort_knob_is_explicit_none_and_unrecorded_values_stay_unknown() {
        assert_eq!(
            reported_effort_value(Some("high"), Some("effort_level")).as_deref(),
            Some("high")
        );
        assert_eq!(
            reported_effort_value(None, Some(EFFORT_SOURCE_NO_KNOB)).as_deref(),
            Some(REPORTED_EFFORT_NONE)
        );
        assert_eq!(
            reported_effort_value(Some(""), Some(EFFORT_SOURCE_NO_KNOB)).as_deref(),
            Some(REPORTED_EFFORT_NONE)
        );
        assert_eq!(reported_effort_value(None, None), None);
        assert_eq!(reported_effort_value(Some(""), Some("effort_level")), None);
    }
}

#[cfg(test)]
mod pause_reason_tests {
    use super::*;

    #[test]
    fn rejects_empty_and_whitespace_only() {
        assert_eq!(PauseReason::new(""), Err(PauseReasonError::Empty));
        assert_eq!(PauseReason::new("   \t\n"), Err(PauseReasonError::Empty));
    }

    #[test]
    fn trims_and_accepts_a_real_reason() {
        let reason = PauseReason::new("  investigating a spike in failed dispatch attempts  ").unwrap();
        assert_eq!(reason.as_str(), "investigating a spike in failed dispatch attempts");
    }
}
