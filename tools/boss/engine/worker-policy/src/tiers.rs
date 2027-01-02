//! Shared tiers and exhaustive proposal-kind admission.
use boss_protocol::{ProposalKind, WorkerTierDenial, WorkerTierDenialReason};

use crate::WorkerVerbDecision;

/// Authorization tier for a frontend RPC.
///
/// - `User`: any local client (the human's `boss` CLI, the macOS app,
///   read-only callers, and any documented `bossctl` verb that has no
///   privileged side effect — e.g. `workspace summary`).
/// - `AppOrBoss`: privileged operations the app and the Boss session
///   may both invoke. This is the right level for the imperative
///   `bossctl` verbs (`probe`, `agents stop`, `agents transcript`,
///   `work cancel`): the human runs them from wherever they happen
///   to be — Boss pane, app shell, *inside a worker pane*, or a
///   plain terminal that descends from neither trust root. The
///   admission rule is "descendant of app or Boss, OR not a
///   descendant of any registered worker pane" — workers are the
///   only sibling-process adversary in the V2 threat model, so
///   excluding worker subtrees is sufficient. Earlier revisions
///   gated strictly on app/Boss subtree membership and locked the
///   coordinator out whenever it ran from a shell outside both
///   (e.g. a tmux pane started before the app launched).
/// - `BossOnly`: privilege gate for operations reserved to the human/app
///   and the Boss session (for example `ReapRun`, `RetirePane`). Evaluated
///   by `authorize_rpc`: admits descendants of `current_boss_pid`, and when
///   that pid is unregistered, descendants of the app that are not registered
///   worker shells. This is *not* a verb-policy classification;
///   [`crate::verb_decision`] treats it as trusted (`Allow`), matching
///   `User` / `AppOrBoss`. Coordinator HumanOnly verbs use
///   [`RpcTier::Coordinator`] instead.
/// - `Worker`: the odd one out — a *classification* rather than a
///   privilege level. `authorize_rpc(Worker, peer)` asks "is this
///   peer a live worker session?", i.e. does its process ancestry
///   contain a registered worker pane shell. It is the inverse of the
///   worker-exclusion clause the two tiers above use as a fallback.
///   Unlike the other tiers it is deliberately *not* permissive in
///   test mode: "no trust roots configured" must not mean "everything
///   is a worker", or an engine started without the macOS app would
///   confine the coordinator to worker tier.
///
///   The live connection-level gate that actually admits a connection
///   to this crate's verb policy does not go through
///   `authorize_rpc(Worker, ..)` — in the engine core crate's
///   `app/trust.rs` it calls `ServerState::classify_peer` once per
///   connection, then enforces `Worker` behind the `worker_rpc_tier`
///   flag, `Progression` unconditionally, and `Coordinator` against
///   [`boss_protocol::CoordinatorAccess`] (`handle_frontend_connection`,
///   `worker_tier_denial`). `authorize_rpc(Worker, ..)` delegates to
///   the same `classify_peer` call and exists for handlers or tests
///   that want to ask the classification question through the generic
///   `authorize_rpc` entry point rather than reaching for
///   `classify_peer` directly; it is not itself on the production
///   dispatch path.
/// - `Coordinator`: a classification like `Worker` and `Progression`.
///   `verb_decision(Coordinator, request)` evaluates
///   [`boss_protocol::CoordinatorAccess`] so verbs marked
///   [`boss_protocol::CoordinatorAccess::HumanOnly`] are refused before
///   dispatch, while `InteractiveConditional` is allowed here and then
///   gated on the peer class by the engine's `coordinator_denial`. `authorize_rpc(Coordinator, peer)` asks whether the peer
///   classifies as an interactive or background coordinator.
/// - `Progression`: a classification like `Worker`, for a progression
///   session (an agent that unblocks stuck work). Its verb surface is
///   deny-by-default and smaller than a worker's (each request names an
///   independent progression decision on the request contract), and it is
///   enforced regardless of the `worker_rpc_tier` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcTier {
    User,
    AppOrBoss,
    BossOnly,
    Coordinator,
    Worker,
    Progression,
}

/// Every kind must be reviewed for both agent tiers when the vocabulary grows.
///
/// Three groups, so a kind is never reachable by an agent tier nobody decided
/// it for:
///
/// - **Worker-only kinds** (`pr-created`, the `review-*` kinds, `blocked`, …):
///   a progression session holds no checkout and opens no PR, so they are
///   closed to it.
/// - **Shared kinds** (`followup-task`, `done`): both agent tiers. `done` is how
///   a progression run declares its disposition; `followup-task` is the
///   existing non-blocking follow-up.
/// - **Progression verbs** ([`ProposalKind::PROGRESSION_VERBS`]): they mutate the
///   taxonomy, so a worker never gets them. Each is enabled for `Progression`
///   alongside its scoped handler (`WorkDb::submit_progression_verb`), which
///   re-checks the caller's neighbourhood for every target it touches.
pub fn proposal_kind_decision(tier: RpcTier, kind: ProposalKind) -> WorkerVerbDecision {
    let verb = || format!("SubmitProposal:{}", kind.as_str());
    match kind {
        ProposalKind::Attention
        | ProposalKind::Blocked
        | ProposalKind::DeferredScope
        | ProposalKind::DesignQuestion
        | ProposalKind::AutomationOutcome
        | ProposalKind::PrCreated
        | ProposalKind::ProjectPlan
        | ProposalKind::ReviewGuide
        | ProposalKind::ReviewReport
        | ProposalKind::ReviewVerdict
        | ProposalKind::FindingDisposition
        | ProposalKind::FindingDecision
        | ProposalKind::MergeIntentReview
        | ProposalKind::ReviewOutcomes
        | ProposalKind::Wait => match tier {
            RpcTier::Progression => WorkerVerbDecision::Deny(Box::new(WorkerTierDenial::progression(
                verb(),
                WorkerTierDenialReason::ProgressionScope,
                format!("proposal kind `{kind}` is not enabled for them."),
                None,
            ))),
            RpcTier::Worker | RpcTier::User | RpcTier::AppOrBoss | RpcTier::BossOnly | RpcTier::Coordinator => {
                WorkerVerbDecision::Allow
            }
        },
        ProposalKind::FollowupTask | ProposalKind::RunDone | ProposalKind::EffortEscalation => {
            WorkerVerbDecision::Allow
        }
        ProposalKind::Revise
        | ProposalKind::SupersedeRevision
        | ProposalKind::Precursor
        | ProposalKind::Depend
        | ProposalKind::Undepend
        | ProposalKind::Redispatch
        | ProposalKind::ClearSignal
        | ProposalKind::ArchiveRevision
        | ProposalKind::Unblock => match tier {
            RpcTier::Worker => WorkerVerbDecision::Deny(Box::new(WorkerTierDenial::closed(
                verb(),
                WorkerTierDenialReason::MutatingTaxonomy,
            ))),
            RpcTier::Progression | RpcTier::User | RpcTier::AppOrBoss | RpcTier::BossOnly | RpcTier::Coordinator => {
                WorkerVerbDecision::Allow
            }
        },
    }
}
