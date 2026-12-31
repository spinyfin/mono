//! Shadow routing: what the router would have chosen for a launch, stored
//! beside the legacy driver decision. It changes no launch.
//!
//! The legacy paths only *mark* an execution from inside their own
//! transaction, pushing into a bounded, coalescing queue ([`MarkQueue`]) read
//! by a dedicated worker thread. A mark is enqueued at execution insert, when
//! the legacy decision or a quota-type wait clears, on a retryable pre-start
//! failure (after recording the failed outcome), and when a refresh observes a
//! change in the execution's router request facts or relevant fleet state
//! (holds, capacity, quota snapshot marker, or live runs). Repeated unchanged
//! defer/release retries are skipped before enqueueing. When the queue is full,
//! pending marks are dropped and counted in `router_shadow_marks_dropped`; the
//! next outcome for an execution whose decision mark was dropped is discarded
//! and counted so it cannot attach to an older decision row.
//!
//! A mark carries only the execution id, so a decision reflects the state at
//! the time the thread evaluates it, not at the time of the mark. A thread that
//! is behind evaluates an insert mark against admission-time state.
//!
//! Policy lives above storage: the engine installs a [`ShadowRouter`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Condvar, LazyLock, PoisonError};
use std::time::{Duration, Instant};

use boss_engine_utils::epoch_time::now_epoch_secs;
use boss_feature_flags::ROUTER_SHADOW_FLAG;
use boss_protocol::{EffortLevel, ReasoningMode, ReviewClassification, ReviewProfile};

use super::*;

/// How long one read of the fleet history serves later decisions when the
/// lightweight fleet signature (holds, concurrency caps, live counts, quota
/// snapshot marker) has not changed. Repeat unchanged claim retries are
/// suppressed before enqueueing; this bound limits how long quota history and
/// finished-run projections are reused across distinct evaluations.
const FLEET_REUSE: Duration = Duration::from_secs(5);

/// Upper bound on distinct pending decision marks. Repeated marks for the same
/// execution coalesce before this cap applies.
pub(crate) const MAX_PENDING_DECISIONS: usize = 256;

/// Upper bound on pending launch-outcome marks. Consecutive outcomes for the
/// same execution coalesce before this cap applies.
pub(crate) const MAX_PENDING_OUTCOMES: usize = 256;

/// Upper bound on remembered execution ids whose decision mark was dropped.
const MAX_DROPPED_DECISION_IDS: usize = 512;

boss_metrics::register_counter!(
    ROUTER_SHADOW_MARKS_DROPPED,
    "router_shadow_marks_dropped",
    "Shadow routing marks dropped because the pending queue was full."
);

pub(crate) fn register_metrics(registry: &boss_metrics::Registry) {
    registry.register_counter(&ROUTER_SHADOW_MARKS_DROPPED);
}

/// The policy behind shadow routing. Implementations must not call back into
/// the [`WorkDb`].
pub trait ShadowRouter: Send + Sync + 'static {
    fn route(&self, fleet: &RouterFleetInputs, request: &ShadowRouteRequest, now_epoch_s: i64) -> Result<ShadowRoute>;

    /// Precompute history-derived state once per loaded fleet snapshot. When
    /// this returns `Some`, the shadow worker reuses the prepared value across
    /// executions and timestamps instead of cloning [`RouterFleetInputs`] for
    /// every decision.
    fn prepare_fleet(&self, _fleet: &RouterFleetInputs) -> Option<Box<dyn PreparedShadowFleet>> {
        None
    }
}

/// A fleet snapshot prepared once for repeated shadow routing decisions.
pub trait PreparedShadowFleet: Send + Sync + 'static {
    /// Route `request` as `request.execution_id` sees the fleet (excluding
    /// itself from live runs and concurrency occupancy).
    fn route(&self, request: &ShadowRouteRequest, now_epoch_s: i64) -> Result<ShadowRoute>;
}

/// The stored facts about one execution that routing reads.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ShadowRouteRequest {
    pub execution_id: String,
    pub work_item_id: String,
    pub execution_kind: ExecutionKind,
    pub task_kind: TaskKind,
    #[builder(default)]
    pub created_via: String,
    pub review_member_role: Option<ReviewBatchMemberRole>,
    pub review_profile: Option<ReviewProfile>,
    pub review_effort: Option<EffortLevel>,
    #[builder(default)]
    pub critical: bool,
    pub effort_level: Option<EffortLevel>,
    pub reasoning: Option<ReasoningMode>,
    #[builder(default)]
    pub design_reasoning_effort_xhigh: bool,
    /// Product slug.
    pub product: Option<String>,
    pub family: String,
    /// `created_via` of each revision in the family.
    #[builder(default)]
    pub family_revision_created_via: Vec<String>,
    pub family_first_driver: Option<String>,
    /// The row's own `--driver` / `--model`. Empty for review kinds, whose
    /// drivers the row does not choose.
    pub pinned_driver: Option<String>,
    pub pinned_model: Option<String>,
    pub product_default_driver: Option<String>,
    pub product_default_model: Option<String>,
    pub legacy_driver: Option<String>,
}

/// What the router chose, as the columns `route_decisions` stores.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ShadowRoute {
    pub policy_digest: String,
    pub work_class: String,
    pub band: String,
    pub tier: String,
    pub chosen_driver: Option<String>,
    pub chosen_model: Option<String>,
    pub chosen_effort: Option<String>,
    pub basis: String,
    pub wait_reason: Option<String>,
    pub next_eligible_at: Option<i64>,
    /// The whole decision, candidates included.
    pub decision_json: serde_json::Value,
}

/// The legacy driver decision an execution has when its shadow is taken.
#[derive(Debug, serde::Serialize)]
struct LegacyDecision {
    /// `None` when the legacy path named no driver because it is waiting or
    /// refused.
    driver: Option<String>,
    reason: String,
    split_at_decision: Option<serde_json::Value>,
}

impl LegacyDecision {
    fn split_field(&self, name: &str) -> Option<String> {
        Some(self.split_at_decision.as_ref()?.get(name)?.as_str()?.to_owned())
    }
}

enum Mark {
    Decide(String),
    Outcome {
        execution_id: String,
        outcome: &'static str,
    },
    Flush(Sender<()>),
}

#[derive(Default, bon::Builder)]
struct MarkQueueState {
    items: VecDeque<Mark>,
    pending_decisions: usize,
    pending_outcomes: usize,
    dropped_decisions: u64,
    dropped_outcomes: u64,
    discarded_outcomes: u64,
    /// Execution ids whose most recent decision mark was dropped due to queue
    /// saturation. The next outcome for each id is discarded so it cannot land
    /// on an older decision row.
    dropped_decision_ids: HashSet<String>,
    dropped_decision_order: VecDeque<String>,
    /// Last observed router-input signature per execution id for suppressing
    /// unchanged refresh marks.
    last_signatures: HashMap<String, u64>,
    closed: bool,
}

impl MarkQueueState {
    fn remember_dropped_decision(&mut self, execution_id: &str) {
        if self.dropped_decision_ids.contains(execution_id) {
            return;
        }
        if self.dropped_decision_ids.len() >= MAX_DROPPED_DECISION_IDS
            && let Some(oldest) = self.dropped_decision_order.pop_front()
        {
            self.dropped_decision_ids.remove(&oldest);
        }
        self.dropped_decision_ids.insert(execution_id.to_owned());
        self.dropped_decision_order.push_back(execution_id.to_owned());
    }

    fn clear_dropped_decision(&mut self, execution_id: &str) {
        if self.dropped_decision_ids.remove(execution_id) {
            self.dropped_decision_order.retain(|id| id != execution_id);
        }
    }
}

/// Bounded, coalescing queue shared between marking sites and the shadow
/// worker. All push operations avoid blocking and perform no logging or I/O so
/// callers inside SQLite transactions never stall.
struct MarkQueue {
    state: Mutex<MarkQueueState>,
    ready: Condvar,
}

impl MarkQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(MarkQueueState::default()),
            ready: Condvar::new(),
        }
    }

    fn push(&self, mark: Mark) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        match mark {
            Mark::Decide(execution_id) => {
                // Coalesce into an earlier pending decision when no outcome for
                // the same execution sits after it (which must stay ordered
                // after the decision it annotates).
                for item in state.items.iter().rev() {
                    match item {
                        Mark::Decide(id) if id == &execution_id => {
                            state.clear_dropped_decision(&execution_id);
                            return;
                        }
                        Mark::Outcome { execution_id: id, .. } if id == &execution_id => break,
                        _ => {}
                    }
                }
                if state.pending_decisions >= MAX_PENDING_DECISIONS {
                    state.dropped_decisions = state.dropped_decisions.saturating_add(1);
                    state.remember_dropped_decision(&execution_id);
                    self.ready.notify_one();
                    return;
                }
                state.clear_dropped_decision(&execution_id);
                state.pending_decisions += 1;
                state.items.push_back(Mark::Decide(execution_id));
            }
            Mark::Outcome { execution_id, outcome } => {
                if state.dropped_decision_ids.contains(&execution_id) {
                    state.clear_dropped_decision(&execution_id);
                    state.discarded_outcomes = state.discarded_outcomes.saturating_add(1);
                    self.ready.notify_one();
                    return;
                }
                for item in state.items.iter_mut().rev() {
                    match item {
                        Mark::Outcome {
                            execution_id: id,
                            outcome: pending,
                        } if id == &execution_id => {
                            if *pending == ROUTE_LAUNCH_OUTCOME_STARTED
                                && outcome == ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF
                            {
                                *pending = outcome;
                            }
                            return;
                        }
                        Mark::Decide(id) if id == &execution_id => break,
                        _ => {}
                    }
                }
                if state.pending_outcomes >= MAX_PENDING_OUTCOMES {
                    state.dropped_outcomes = state.dropped_outcomes.saturating_add(1);
                    self.ready.notify_one();
                    return;
                }
                state.pending_outcomes += 1;
                state.items.push_back(Mark::Outcome { execution_id, outcome });
            }
            Mark::Flush(ack) => {
                state.items.push_back(Mark::Flush(ack));
            }
        }
        self.ready.notify_one();
    }

    fn record_signature(&self, execution_id: &str, signature: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        state.last_signatures.insert(execution_id.to_owned(), signature);
    }

    fn push_decide_if_changed(&self, execution_id: &str, signature: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return false;
        }
        if state.last_signatures.get(execution_id).copied() == Some(signature) {
            return false;
        }
        state.last_signatures.insert(execution_id.to_owned(), signature);
        drop(state);
        self.push(Mark::Decide(execution_id.to_owned()));
        true
    }

    fn pop(&self) -> Option<(Option<Mark>, u64, u64, u64)> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if !state.items.is_empty()
                || state.dropped_decisions > 0
                || state.dropped_outcomes > 0
                || state.discarded_outcomes > 0
            {
                let dropped_decisions = std::mem::take(&mut state.dropped_decisions);
                let dropped_outcomes = std::mem::take(&mut state.dropped_outcomes);
                let discarded_outcomes = std::mem::take(&mut state.discarded_outcomes);
                let mark = state.items.pop_front();
                match &mark {
                    Some(Mark::Decide(_)) => state.pending_decisions = state.pending_decisions.saturating_sub(1),
                    Some(Mark::Outcome { .. }) => state.pending_outcomes = state.pending_outcomes.saturating_sub(1),
                    Some(Mark::Flush(_)) | None => {}
                }
                return Some((mark, dropped_decisions, dropped_outcomes, discarded_outcomes));
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        self.ready.notify_all();
    }
}

/// Marking sites deep in a transaction hold only the [`Connection`], so the
/// sinks are keyed by its address. An entry lives as long as its [`WorkDb`].
static SINKS: LazyLock<Mutex<HashMap<usize, Arc<MarkQueue>>>> = LazyLock::new(Default::default);

fn connection_key(conn: &Connection) -> usize {
    std::ptr::from_ref(conn) as usize
}

fn sink_for(conn: &Connection) -> Option<Arc<MarkQueue>> {
    let sinks = SINKS.lock().unwrap_or_else(PoisonError::into_inner);
    sinks.get(&connection_key(conn)).cloned()
}

fn mark(conn: &Connection, mark: Mark) {
    if let Some(sink) = sink_for(conn) {
        sink.push(mark);
    }
}

/// Ask for a shadow decision beside the legacy one for `execution_id`.
pub(crate) fn mark_decision(conn: &Connection, execution_id: &str) {
    let Some(sink) = sink_for(conn) else {
        return;
    };
    match shadow_input_signature_conn(conn, execution_id) {
        Ok(Some(sig)) => sink.record_signature(execution_id, sig),
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(execution_id, error = %format!("{err:#}"), "router shadow signature failed");
        }
    }
    sink.push(Mark::Decide(execution_id.to_owned()));
}

/// Ask for a shadow decision when any router-relevant request fact or fleet
/// state (holds, concurrency caps, quota snapshot marker, live counts excluding
/// `execution_id`) differs from the last marked signature. Unchanged retries
/// are skipped without enqueueing or waking the shadow worker.
pub(crate) fn mark_decision_if_inputs_changed(conn: &Connection, execution_id: &str) {
    let Some(sink) = sink_for(conn) else {
        return;
    };
    if crate::route_flags::router_flag_conn(conn, ROUTER_SHADOW_FLAG)
        .ok()
        .flatten()
        == Some(false)
    {
        return;
    }
    match shadow_input_signature_conn(conn, execution_id) {
        Ok(Some(sig)) => {
            sink.push_decide_if_changed(execution_id, sig);
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(execution_id, error = %format!("{err:#}"), "router shadow signature failed");
        }
    }
}

/// Record on the latest shadow decision how the launch ended.
pub(crate) fn mark_launch_outcome(conn: &Connection, execution_id: &str, outcome: &'static str) {
    mark(
        conn,
        Mark::Outcome {
            execution_id: execution_id.to_owned(),
            outcome,
        },
    );
}

/// A `WorkDb`'s running shadow worker. Dropping it closes the worker's queue.
pub(crate) struct Installed {
    key: usize,
    sink: Arc<MarkQueue>,
}

impl Drop for Installed {
    fn drop(&mut self) {
        SINKS.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.key);
        self.sink.close();
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Start recording shadow decisions with `router`. The first call wins.
    pub fn install_shadow_router(&self, router: Arc<dyn ShadowRouter>) -> Result<()> {
        let key = connection_key(&*self.connect()?);
        self.route_shadow.get_or_init(|| {
            let sink = Arc::new(MarkQueue::new());
            let marks = Arc::clone(&sink);
            let worker = Worker {
                conn: Arc::clone(&self.conn),
                metrics: Arc::clone(&self.persona_metrics),
                router,
                fleet: None,
            };
            if let Err(err) = std::thread::Builder::new()
                .name("router-shadow".to_owned())
                .spawn(move || worker.run(marks))
            {
                tracing::warn!(
                    ?err,
                    "router shadow: worker did not start; no shadow decisions are recorded"
                );
            }
            SINKS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, Arc::clone(&sink));
            Installed { key, sink }
        });
        Ok(())
    }

    /// Record how the launch of `execution_id` ended on its latest shadow
    /// decision: [`ROUTE_LAUNCH_OUTCOME_STARTED`] or
    /// [`ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF`].
    pub fn note_route_launch_outcome(&self, execution_id: &str, outcome: &'static str) {
        if let Some(installed) = self.route_shadow.get() {
            installed.sink.push(Mark::Outcome {
                execution_id: execution_id.to_owned(),
                outcome,
            });
        }
    }

    /// Block until every mark made so far has been handled. Do not call while
    /// holding a connection.
    pub fn flush_route_shadow(&self) {
        let Some(installed) = self.route_shadow.get() else {
            return;
        };
        let (ack, done) = channel();
        installed.sink.push(Mark::Flush(ack));
        let _ = done.recv();
    }
}

enum CachedFleet {
    Prepared(Box<dyn PreparedShadowFleet>),
    Raw(Box<RouterFleetInputs>),
}

struct Worker {
    conn: Arc<Mutex<Connection>>,
    metrics: Arc<boss_metrics::Registry>,
    router: Arc<dyn ShadowRouter>,
    fleet: Option<(Instant, u64, CachedFleet)>,
}

impl Worker {
    fn run(mut self, marks: Arc<MarkQueue>) {
        while let Some((mark, dropped_decisions, dropped_outcomes, discarded_outcomes)) = marks.pop() {
            if dropped_decisions > 0 || dropped_outcomes > 0 || discarded_outcomes > 0 {
                let total = dropped_decisions
                    .saturating_add(dropped_outcomes)
                    .saturating_add(discarded_outcomes);
                ROUTER_SHADOW_MARKS_DROPPED.inc_by(&self.metrics, total);
                tracing::warn!(
                    dropped_decisions,
                    dropped_outcomes,
                    discarded_outcomes,
                    "router shadow queue full; dropped pending marks or discarded orphaned outcomes"
                );
            }
            let Some(mark) = mark else {
                continue;
            };
            let (execution_id, result) = match mark {
                Mark::Decide(execution_id) => {
                    let result = self.decide(&execution_id);
                    (execution_id, result)
                }
                Mark::Outcome { execution_id, outcome } => {
                    let result = self.record_outcome(&execution_id, outcome);
                    (execution_id, result)
                }
                Mark::Flush(ack) => {
                    let _ = ack.send(());
                    continue;
                }
            };
            if let Err(err) = result {
                tracing::warn!(
                    execution_id = %execution_id,
                    error = %format!("{err:#}"),
                    "router shadow failed; the legacy decision is unaffected",
                );
            }
        }
    }

    /// Run `read_or_write` on the shared connection. A panic is caught while
    /// the guard is still held, so it cannot poison the connection the legacy
    /// paths use.
    fn with_connection<T>(&self, read_or_write: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut conn = crate::connection_wait::acquire(&self.conn, &self.metrics)?;
        guarded(|| read_or_write(&mut conn))
    }

    fn decide(&mut self, execution_id: &str) -> Result<()> {
        let now = now_epoch_secs();
        let cached = self
            .fleet
            .take()
            .filter(|(read_at, _, _)| read_at.elapsed() < FLEET_REUSE);
        let mut fleet_cache = cached;
        let facts = self.with_connection(|conn| {
            if crate::route_flags::router_flag_conn(conn, ROUTER_SHADOW_FLAG)? == Some(false) {
                return Ok(None);
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let Some((request, legacy)) = load_facts(&tx, execution_id)? else {
                return Ok(None);
            };
            let fleet_sig = fleet_signature_conn(&tx, None)?;
            let fleet = match fleet_cache.take() {
                Some(cached) if cached.1 == fleet_sig => cached,
                _ => (
                    Instant::now(),
                    fleet_sig,
                    CachedFleet::Raw(Box::new(crate::driver::fleet_inputs::load_router_fleet_inputs_conn(
                        &tx, now,
                    )?)),
                ),
            };
            tx.commit()?;
            Ok(Some((request, legacy, fleet)))
        })?;
        let Some((request, legacy, (read_at, fleet_sig, cached_fleet))) = facts else {
            self.fleet = fleet_cache;
            return Ok(());
        };
        // The policy runs off the connection.
        let (cached_fleet, route) = match cached_fleet {
            CachedFleet::Prepared(prepared) => {
                let route = guarded(|| prepared.route(&request, now));
                (CachedFleet::Prepared(prepared), route)
            }
            CachedFleet::Raw(raw) => match guarded(|| Ok(self.router.prepare_fleet(&raw))) {
                Ok(Some(prepared)) => {
                    let route = guarded(|| prepared.route(&request, now));
                    (CachedFleet::Prepared(prepared), route)
                }
                Ok(None) => {
                    let route = guarded(|| self.router.route(&raw.excluding_execution(execution_id), &request, now));
                    (CachedFleet::Raw(raw), route)
                }
                Err(err) => (CachedFleet::Raw(raw), Err(err)),
            },
        };
        self.fleet = Some((read_at, fleet_sig, cached_fleet));
        let route = route?;
        let snapshot = serde_json::json!({ "decision": route.decision_json, "legacy": legacy });
        let input = RecordRouteDecisionInput::builder()
            .execution_id(execution_id)
            .decided_at(now)
            .mode(ROUTE_MODE_SHADOW)
            .policy_digest(route.policy_digest)
            .work_class(route.work_class)
            .band(route.band)
            .tier(route.tier)
            .maybe_chosen_driver(route.chosen_driver)
            .maybe_chosen_model(route.chosen_model)
            .maybe_chosen_effort(route.chosen_effort)
            .basis(route.basis)
            .maybe_legacy_driver(request.legacy_driver)
            .maybe_wait_reason(route.wait_reason)
            .maybe_next_eligible_at(route.next_eligible_at)
            .maybe_trial_key(legacy.split_field("trial_key"))
            .maybe_trial_arm(legacy.split_field("trial_arm"))
            .snapshot_json(snapshot.to_string())
            .build();
        self.with_connection(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if query_execution(&tx, execution_id)?.is_some() {
                crate::route_decisions::record_route_decision_in_tx(&tx, &input)?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Write `outcome` to the latest decision. A start that then fails before
    /// its brief is corrected; an outcome already recorded otherwise stands, so
    /// a later attempt with no decision of its own cannot rewrite it.
    fn record_outcome(&self, execution_id: &str, outcome: &'static str) -> Result<()> {
        self.with_connection(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let recorded: Option<Option<String>> = tx
                .query_row(
                    "SELECT launch_outcome FROM route_decisions WHERE execution_id = ?1 ORDER BY id DESC LIMIT 1",
                    [execution_id],
                    |row| row.get(0),
                )
                .optional()?;
            let writable = match recorded {
                None => false,
                Some(None) => true,
                Some(Some(previous)) => {
                    previous == ROUTE_LAUNCH_OUTCOME_STARTED && outcome == ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF
                }
            };
            if writable {
                crate::route_decisions::update_latest_launch_outcome_in_tx(&tx, execution_id, outcome)?;
            }
            tx.commit()?;
            Ok(())
        })
    }
}

fn guarded<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<&str>()
            .map(|message| (*message).to_owned())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        Err(anyhow::anyhow!("panicked: {message}"))
    })
}

/// The columns of the `tasks` row behind an execution.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct TaskFacts {
    task_kind: String,
    created_via: Option<String>,
    priority: Option<String>,
    effort_level: Option<String>,
    reasoning: Option<String>,
    design_reasoning_effort_xhigh: bool,
    driver: Option<String>,
    model_override: Option<String>,
    product: Option<String>,
    product_default_driver: Option<String>,
    product_default_model: Option<String>,
}

fn load_task_facts(conn: &Connection, task_id: &str) -> Result<Option<TaskFacts>> {
    conn.query_row(
        "SELECT t.kind, t.created_via, t.priority, t.effort_level, t.reasoning,
                t.design_reasoning_effort_xhigh, t.driver, t.model_override,
                p.slug, p.default_driver, p.default_model
           FROM tasks t
           LEFT JOIN products p ON p.id = t.product_id
          WHERE t.id = ?1",
        [task_id],
        |row| {
            Ok(TaskFacts {
                task_kind: row.get(0)?,
                created_via: row.get(1)?,
                priority: row.get(2)?,
                effort_level: row.get(3)?,
                reasoning: row.get(4)?,
                design_reasoning_effort_xhigh: row.get::<_, i64>(5)? != 0,
                driver: row.get(6)?,
                model_override: row.get(7)?,
                product: row.get(8)?,
                product_default_driver: row.get(9)?,
                product_default_model: row.get(10)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn load_facts(conn: &Connection, execution_id: &str) -> Result<Option<(ShadowRouteRequest, LegacyDecision)>> {
    let Some(execution) = query_execution(conn, execution_id)? else {
        return Ok(None);
    };
    let kind = execution.kind;
    let work_item_id = execution.work_item_id;
    let family = crate::chain_helpers::experiment_family_root(conn, &kind, &work_item_id)?;
    let review_kind = matches!(kind, ExecutionKind::PrReview | ExecutionKind::PrReviewGuide);
    // A review guide's work item is a source comparison, so it takes the row of
    // the PR it explains. An answer agent or an automation has no row at all.
    let task = match load_task_facts(conn, &work_item_id)? {
        Some(task) => Some(task),
        None if kind == ExecutionKind::PrReviewGuide => load_task_facts(conn, &family)?,
        None => None,
    };
    let task_kind = match &task {
        Some(task) => task
            .task_kind
            .parse::<TaskKind>()
            .map_err(|err| anyhow::anyhow!("work item {work_item_id}: {err}"))?,
        // The legacy allocation stands a chore in for triage too.
        None if kind == ExecutionKind::AutomationTriage => TaskKind::Chore,
        None => TaskKind::Task,
    };

    let member = crate::review_batches::member_for_execution_in(conn, execution_id)?;
    let review_profile = match &member {
        Some(member) => conn
            .query_row(
                "SELECT classification_json FROM pr_review_batches WHERE id = ?1",
                [&member.batch_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|raw| serde_json::from_str::<ReviewClassification>(&raw).ok())
            .map(|classification| classification.profile),
        None => None,
    };

    let family_revision_created_via = conn
        .prepare_cached(
            "WITH RECURSIVE family(id) AS (
                 SELECT ?1
                 UNION
                 SELECT t.id FROM tasks t JOIN family f ON t.parent_task_id = f.id AND t.kind = 'revision'
             )
             SELECT COALESCE(t.created_via, '')
               FROM tasks t JOIN family f ON f.id = t.id
              WHERE t.kind = 'revision'",
        )?
        .query_map([&family], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let family_first_driver = conn
        .query_row(
            "SELECT first_driver FROM pr_family_outcomes WHERE work_item_id = ?1",
            [&family],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();

    // An answer agent has no row; it runs under the product that owns the
    // document it answers on. A hop that no longer resolves leaves no product,
    // as on the launch path.
    let answer_product = if kind == ExecutionKind::AnswerAgent {
        crate::driver_lookup::answer_agent_owner_product_on(conn, &work_item_id)
            .ok()
            .flatten()
    } else {
        None
    };
    let legacy = load_legacy_decision(
        conn,
        execution_id,
        answer_product
            .as_ref()
            .and_then(|product| product.default_driver.as_deref()),
    )?;
    let present = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
    let mut request = ShadowRouteRequest::builder()
        .execution_id(execution_id)
        .work_item_id(work_item_id)
        .execution_kind(kind)
        .task_kind(task_kind)
        .maybe_review_member_role(member.as_ref().map(|member| member.role))
        .maybe_review_profile(review_profile)
        .maybe_review_effort(member.and_then(|member| member.provider_effort.parse().ok()))
        .family(family)
        .family_revision_created_via(family_revision_created_via)
        .maybe_family_first_driver(family_first_driver)
        .maybe_legacy_driver(legacy.driver.clone())
        .build();
    if let Some(task) = task {
        request.created_via = task.created_via.unwrap_or_default();
        request.critical = task
            .priority
            .as_deref()
            .is_some_and(crate::critical_priority::is_critical);
        request.effort_level = present(task.effort_level).and_then(|value| value.parse().ok());
        request.reasoning = present(task.reasoning).and_then(|value| value.parse().ok());
        request.design_reasoning_effort_xhigh = task.design_reasoning_effort_xhigh;
        request.product = task.product;
        if !review_kind {
            request.pinned_driver = present(task.driver);
            request.pinned_model = present(task.model_override);
            request.product_default_driver = present(task.product_default_driver);
            request.product_default_model = present(task.product_default_model);
        }
    }
    if let Some(product) = answer_product {
        request.product = Some(product.slug);
        request.product_default_driver = present(product.default_driver);
        request.product_default_model = present(product.default_model);
    }
    Ok(Some((request, legacy)))
}

/// The recorded legacy decision. An execution the legacy path records nothing
/// for (an answer agent) runs on the default driver — `product_default_driver`
/// if set, else the engine's — which is reported as such.
fn load_legacy_decision(
    conn: &Connection,
    execution_id: &str,
    product_default_driver: Option<&str>,
) -> Result<LegacyDecision> {
    let recorded = conn
        .query_row(
            "SELECT driver, reason, split_at_decision FROM execution_driver_decisions WHERE execution_id = ?1",
            [execution_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let (driver, reason, split) =
        recorded.unwrap_or_else(|| (None, crate::driver_allocation::REASON_DEFAULT.to_owned(), None));
    let driver = driver.or_else(|| {
        (reason == crate::driver_allocation::REASON_DEFAULT)
            .then(|| boss_engine_effort::resolve_driver(None, product_default_driver))
    });
    Ok(LegacyDecision {
        driver,
        reason,
        split_at_decision: split.and_then(|raw| serde_json::from_str(&raw).ok()),
    })
}

/// Lightweight deterministic hash (FNV-1a 64-bit) for detecting changes to
/// router inputs without loading 30-day quota or run histories.
struct SigHasher(u64);

impl SigHasher {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
        self.0 ^= 0xff;
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
    }

    fn write_opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(v) => {
                self.write_bytes(b"1");
                self.write_bytes(v.as_bytes());
            }
            None => self.write_bytes(b"0"),
        }
    }

    fn write_i64(&mut self, n: i64) {
        self.write_bytes(&n.to_le_bytes());
    }

    fn finish(self) -> u64 {
        self.0
    }
}

/// Cheap signature of the mutable fleet state that routing reads (traffic
/// split, holds, concurrency caps, quota snapshot marker, and live counts).
/// Passing `excluding_execution_id` keeps a row's own `ready <-> claimed`
/// transitions from looking like a fleet change during retry loops.
fn fleet_signature_conn(conn: &Connection, excluding_execution_id: Option<&str>) -> Result<u64> {
    let mut h = SigHasher::new();
    let mut meta_stmt = conn.prepare_cached(
        "SELECT key, value FROM metadata
          WHERE key IN (
              'driver_traffic_split',
              'bedrock_traffic_allocation',
              'openrouter_traffic_allocation',
              'openrouter_max_workers',
              'driver_exhaustion',
              'driver_credential_failures',
              'driver_cli_admission',
              'driver_cli_admission_enabled',
              'kiro_concurrency',
              'kiro_concurrency_config',
              'bedrock_concurrency',
              'bedrock_concurrency_config'
          )
          OR key LIKE '%credit%'
          ORDER BY key",
    )?;
    let meta_rows = meta_stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    for row in meta_rows {
        let (k, v) = row?;
        h.write_bytes(k.as_bytes());
        h.write_bytes(v.as_bytes());
    }
    let (q_count, q_max_id, q_max_obs): (i64, i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(id), 0), COALESCE(MAX(observed_at_epoch_s), 0)
           FROM driver_quota_snapshots",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    h.write_i64(q_count);
    h.write_i64(q_max_id);
    h.write_i64(q_max_obs);

    let exclude = excluding_execution_id.unwrap_or("");
    let mut live_stmt = conn.prepare_cached(
        "SELECT status, COALESCE(driver, ''), COUNT(*)
           FROM work_executions
          WHERE status IN ('claimed', 'running', 'waiting_human')
            AND id != ?1
          GROUP BY status, COALESCE(driver, '')
          ORDER BY status, COALESCE(driver, '')",
    )?;
    let live_rows = live_stmt.query_map([exclude], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in live_rows {
        let (status, driver, count) = row?;
        h.write_bytes(status.as_bytes());
        h.write_bytes(driver.as_bytes());
        h.write_i64(count);
    }
    Ok(h.finish())
}

/// Combined signature of an execution's request facts, legacy decision, and
/// mutable fleet state (excluding itself from live counts).
fn shadow_input_signature_conn(conn: &Connection, execution_id: &str) -> Result<Option<u64>> {
    let Some((kind, work_item_id, exec_driver, exec_model, exec_created_via)) = conn
        .query_row(
            "SELECT kind, work_item_id, driver, model, created_via
               FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut h = SigHasher::new();
    h.write_bytes(kind.as_bytes());
    h.write_bytes(work_item_id.as_bytes());
    h.write_opt_str(exec_driver.as_deref());
    h.write_opt_str(exec_model.as_deref());
    h.write_opt_str(exec_created_via.as_deref());

    if let Some((
        task_kind,
        created_via,
        priority,
        effort,
        reasoning,
        design_xhigh,
        driver,
        model_override,
        product_slug,
        default_driver,
        default_model,
    )) = conn
        .query_row(
            "SELECT t.kind, t.created_via, t.priority, t.effort_level, t.reasoning,
                    t.design_reasoning_effort_xhigh, t.driver, t.model_override,
                    p.slug, p.default_driver, p.default_model
               FROM tasks t
               LEFT JOIN products p ON p.id = t.product_id
              WHERE t.id = ?1",
            [&work_item_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                ))
            },
        )
        .optional()?
    {
        h.write_bytes(task_kind.as_bytes());
        h.write_opt_str(created_via.as_deref());
        h.write_opt_str(priority.as_deref());
        h.write_opt_str(effort.as_deref());
        h.write_opt_str(reasoning.as_deref());
        h.write_i64(design_xhigh);
        h.write_opt_str(driver.as_deref());
        h.write_opt_str(model_override.as_deref());
        h.write_opt_str(product_slug.as_deref());
        h.write_opt_str(default_driver.as_deref());
        h.write_opt_str(default_model.as_deref());
    }

    if let Some((leg_driver, leg_reason, leg_split)) = conn
        .query_row(
            "SELECT driver, reason, split_at_decision
               FROM execution_driver_decisions WHERE execution_id = ?1",
            [execution_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
    {
        h.write_opt_str(leg_driver.as_deref());
        h.write_bytes(leg_reason.as_bytes());
        h.write_opt_str(leg_split.as_deref());
    }

    if let Some((role, effort, class_json)) = conn
        .query_row(
            "SELECT m.role, m.provider_effort, b.classification_json
               FROM pr_review_batch_members m
               JOIN pr_review_batches b ON b.id = m.batch_id
              WHERE m.execution_id = ?1",
            [execution_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
    {
        h.write_bytes(role.as_bytes());
        h.write_bytes(effort.as_bytes());
        h.write_bytes(class_json.as_bytes());
    }

    if let Some(first_driver) = conn
        .query_row(
            "SELECT first_driver FROM pr_family_outcomes WHERE work_item_id = ?1",
            [&work_item_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
    {
        h.write_opt_str(Some(first_driver.as_str()));
    }

    h.write_i64(fleet_signature_conn(conn, Some(execution_id))? as i64);
    Ok(Some(h.finish()))
}

#[cfg(test)]
#[path = "route_shadow_tests.rs"]
mod tests;
