//! Pool and execution-kind attribution stamped onto a slot at spawn.

use boss_protocol::{ExecutionKind, LiveWorkerMetadata};

/// Attributed worker-pool label for a live run (`"main"`, `"automation"`,
/// `"review"`, or `"progression"`). Matches
/// [`crate::coordinator::ExecutionCoordinator::attributed_pool_label`]:
/// progression runs always report `"progression"` (whatever produced the stuck
/// item they are bound to), PR reviews and review guides always report
/// `"review"`, automation triage and other automation-sourced work report
/// `"automation"`, everything else reports `"main"`. Independent of which physical slot the run
/// occupies (automation can spill into a main-pool spill-page slot).
///
/// Used at spawn registration to stamp [`boss_protocol::LiveWorkerState::pool`] so
/// `bossctl agents list` can render pool without joining the execution
/// table or re-deriving attribution.
pub fn attributed_pool_label(kind: ExecutionKind, has_source_automation: bool) -> &'static str {
    match kind {
        ExecutionKind::Progression => "progression",
        ExecutionKind::PrReview | ExecutionKind::PrReviewGuide => "review",
        ExecutionKind::AutomationTriage => "automation",
        _ if has_source_automation => "automation",
        _ => "main",
    }
}

/// Pool + execution-kind stamps carried into
/// [`crate::LiveWorkerStateRegistry::register_spawn_with_capabilities`] so production
/// dispatch can populate [`boss_protocol::LiveWorkerState::pool`] / [`boss_protocol::LiveWorkerState::kind`]
/// without growing the register-spawn arity further. Both fields are `None`
/// for tests and any spawn path that does not know them.
#[derive(bon::Builder, Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveSpawnRouting {
    /// Attributed pool (`"main"` / `"automation"` / `"review"`).
    pub pool: Option<String>,
    /// Execution kind snake_case string (see [`ExecutionKind::as_str`]).
    pub kind: Option<String>,
    /// Driver slug the run actually launched on (e.g. `"bedrock"`,
    /// `"openrouter"`, `"claude"`). `None` for tests that do not name one.
    pub driver: Option<String>,
    /// `Some(true)` for a local worker hosted in a tmux session, stamped
    /// at spawn (or read from the durable run row on re-adoption).
    /// `Some(false)` marks a local run whose durable tmux stamp is missing —
    /// an invariant failure, never a supported hosting mode. `None` where
    /// tmux hosting isn't meaningful — e.g. remote workers, which have no
    /// local pane.
    pub tmux_hosted: Option<bool>,
    /// Badge type, project, host, and start-time stamps. Empty for tests and
    /// spawn paths without a work item.
    #[builder(default)]
    pub metadata: LiveWorkerMetadata,
    /// The run's driver can move a call to the background according to its
    /// transcript, so a restored `Yielded` checkpoint may be such a call.
    #[builder(default)]
    pub restores_backgrounded_yields: bool,
}

impl LiveSpawnRouting {
    /// All fields unset — the historical test/default shape.
    pub fn none() -> Self {
        Self::default()
    }

    /// Stamp pool + kind for a production dispatch that has no local tmux
    /// worker — e.g. the remote-worker registration path, which has no
    /// local pane at all. Use [`Self::new_with_hosting`] for a local spawn.
    pub fn new(pool: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            pool: Some(pool.into()),
            kind: Some(kind.into()),
            driver: None,
            tmux_hosted: None,
            metadata: LiveWorkerMetadata::default(),
            restores_backgrounded_yields: false,
        }
    }

    /// Stamp pool, kind, and the tmux-hosting stamp for a local production
    /// dispatch (`start_worker`, or re-adoption from the durable run row).
    pub fn new_with_hosting(pool: Option<String>, kind: impl Into<String>, tmux_hosted: bool) -> Self {
        Self {
            pool,
            kind: Some(kind.into()),
            driver: None,
            tmux_hosted: Some(tmux_hosted),
            metadata: LiveWorkerMetadata::default(),
            restores_backgrounded_yields: false,
        }
    }

    /// Keep a restored `Yielded` call through unrelated tool boundaries. Only
    /// for transcript-backgrounding drivers: other drivers report the end of a
    /// yielded call with hooks, which must keep moving the condition.
    pub fn with_backgrounded_yield_restore(mut self, restore: bool) -> Self {
        self.restores_backgrounded_yields = restore;
        self
    }

    /// Attach the engine-resolved metadata (see `live_worker_metadata`).
    pub fn with_metadata(mut self, metadata: LiveWorkerMetadata) -> Self {
        self.metadata = metadata;
        self
    }

    /// Stamp the driver slug the run actually launched on.
    pub fn with_driver(mut self, driver: Option<impl Into<String>>) -> Self {
        self.driver = driver.map(Into::into);
        self
    }
}
