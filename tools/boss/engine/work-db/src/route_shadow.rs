//! Shadow routing: what the router would have chosen for a launch, stored
//! beside the legacy driver decision. It changes no launch.
//!
//! The legacy paths only *mark* an execution: a channel send, made from inside
//! their own transaction. A dedicated thread does the rest. It cannot read
//! until the marking transaction releases the shared connection, so it sees the
//! committed legacy decision, and nothing it does or fails to do reaches the
//! caller.
//!
//! A mark carries only the execution id, so a decision reflects the state at
//! the time the thread evaluates it, not at the time of the mark. A thread that
//! is behind evaluates an insert mark against admission-time state.
//!
//! Policy lives above storage: the engine installs a [`ShadowRouter`].

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{LazyLock, PoisonError};
use std::time::{Duration, Instant};

use boss_engine_utils::epoch_time::now_epoch_secs;
use boss_feature_flags::ROUTER_SHADOW_FLAG;
use boss_protocol::{EffortLevel, ReasoningMode, ReviewClassification, ReviewProfile};

use super::*;

/// How long one read of the fleet state serves later decisions. The dispatch
/// claim re-decides a waiting row on each pass, and the read covers the whole
/// quota history.
const FLEET_REUSE: Duration = Duration::from_secs(5);

/// The policy behind shadow routing. Implementations must not call back into
/// the [`WorkDb`].
pub trait ShadowRouter: Send + Sync + 'static {
    fn route(&self, fleet: &RouterFleetInputs, request: &ShadowRouteRequest, now_epoch_s: i64) -> Result<ShadowRoute>;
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

/// Marking sites deep in a transaction hold only the [`Connection`], so the
/// sinks are keyed by its address. An entry lives as long as its [`WorkDb`].
static SINKS: LazyLock<Mutex<HashMap<usize, Sender<Mark>>>> = LazyLock::new(Default::default);

fn connection_key(conn: &Connection) -> usize {
    std::ptr::from_ref(conn) as usize
}

fn mark(conn: &Connection, mark: Mark) {
    let sinks = SINKS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(sink) = sinks.get(&connection_key(conn)) {
        // A gone worker only means no shadow is recorded.
        let _ = sink.send(mark);
    }
}

/// Ask for a shadow decision beside the legacy one for `execution_id`.
pub(crate) fn mark_decision(conn: &Connection, execution_id: &str) {
    mark(conn, Mark::Decide(execution_id.to_owned()));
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

/// A `WorkDb`'s running shadow worker. Dropping it closes the worker's channel.
pub(crate) struct Installed {
    key: usize,
    sink: Sender<Mark>,
}

impl Drop for Installed {
    fn drop(&mut self) {
        SINKS.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.key);
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Start recording shadow decisions with `router`. The first call wins.
    pub fn install_shadow_router(&self, router: Arc<dyn ShadowRouter>) -> Result<()> {
        let key = connection_key(&*self.connect()?);
        self.route_shadow.get_or_init(|| {
            let (sink, marks) = channel();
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
                .insert(key, sink.clone());
            Installed { key, sink }
        });
        Ok(())
    }

    /// Record how the launch of `execution_id` ended on its latest shadow
    /// decision: [`ROUTE_LAUNCH_OUTCOME_STARTED`] or
    /// [`ROUTE_LAUNCH_OUTCOME_FAILED_BEFORE_BRIEF`].
    pub fn note_route_launch_outcome(&self, execution_id: &str, outcome: &'static str) {
        if let Some(installed) = self.route_shadow.get() {
            let _ = installed.sink.send(Mark::Outcome {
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
        if installed.sink.send(Mark::Flush(ack)).is_ok() {
            let _ = done.recv();
        }
    }
}

struct Worker {
    conn: Arc<Mutex<Connection>>,
    metrics: Arc<boss_metrics::Registry>,
    router: Arc<dyn ShadowRouter>,
    fleet: Option<(Instant, RouterFleetInputs)>,
}

impl Worker {
    fn run(mut self, marks: Receiver<Mark>) {
        for mark in marks {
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
        let cached = self.fleet.take().filter(|(read_at, _)| read_at.elapsed() < FLEET_REUSE);
        let facts = self.with_connection(|conn| {
            if crate::route_flags::router_flag_conn(conn, ROUTER_SHADOW_FLAG)? == Some(false) {
                return Ok(None);
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
            let Some((request, legacy)) = load_facts(&tx, execution_id)? else {
                return Ok(None);
            };
            let fleet = match cached {
                Some(cached) => cached,
                None => (
                    Instant::now(),
                    crate::driver::fleet_inputs::load_router_fleet_inputs_conn(&tx, now)?,
                ),
            };
            tx.commit()?;
            Ok(Some((request, legacy, fleet)))
        })?;
        let Some((request, legacy, fleet)) = facts else {
            return Ok(());
        };
        // The policy runs off the connection.
        let route = guarded(|| {
            self.router
                .route(&fleet.1.excluding_execution(execution_id), &request, now)
        });
        self.fleet = Some(fleet);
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

#[cfg(test)]
#[path = "route_shadow_tests.rs"]
mod tests;
