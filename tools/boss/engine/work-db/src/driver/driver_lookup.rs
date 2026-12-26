//! DB lookup resolving which agent driver governs a given execution.
//!
//! Two callers, and the second is why the non-task-bound path below exists:
//!
//! - the post-hoc interception dispatch on the `PostToolUse` boundary
//!   (`dispatch_post_hoc_interception_on_post_tool_use`), and
//! - `boss_engine::events_socket::handle_connection`, which resolves the driver
//!   for EVERY inbound hook connection before it can decode the payload.
//!   A run this returns `None` for has its whole hook event rejected with
//!   `SocketError::UnresolvedDriver` — including the driver turn boundary
//!   the completion subsystem hangs off.

use crate::*;

use boss_engine_storage_values::pool_policy::REVIEW_GUIDE_DRIVER;

/// The columns [`WorkDb::get_execution_driver_slug`] reads to resolve an
/// execution's driver: the two kinds it short-circuits pool dispatch on and
/// the row/product pin. A named row rather than a five-wide tuple so each
/// column is read back by name at the point it is used.
struct ExecutionDriverRow {
    exec_kind_raw: String,
    task_kind_raw: String,
    task_driver: Option<String>,
    reasoning_raw: Option<String>,
    product_default_driver: Option<String>,
}

/// In-memory outcome after the batch (or single) lookups have been fetched.
enum ResolvedDriverSlug {
    Slug(Option<String>),
    AnswerAgent { work_item_id: String },
}

fn claimed_worker_pool_driver(claimed_worker_id: Option<&str>, unpin_automation: bool) -> Option<String> {
    claimed_worker_id
        .and_then(|worker_id| {
            boss_engine_storage_values::pool_policy::pool_dispatch_policy_for_worker_id_with(
                worker_id,
                unpin_automation,
            )
        })
        .map(|policy| policy.driver.to_owned())
}

fn is_automation_pool_worker(claimed_worker_id: Option<&str>) -> bool {
    claimed_worker_id.is_some_and(|worker_id| {
        worker_id.starts_with(boss_engine_storage_values::pool_policy::AUTOMATION_WORKER_ID_PREFIX)
    })
}

fn launched_driver_from_columns(driver: Option<&str>, model: Option<&str>) -> Option<String> {
    let driver = driver.filter(|value| !value.is_empty())?;
    model.filter(|value| !value.is_empty())?;
    Some(driver.to_owned())
}

/// Task-bound half of [`WorkDb::get_execution_driver_slug`]: pool short-circuit,
/// live pin, recorded allocation, then the ordinary default chain.
fn resolve_task_bound_driver(
    execution_id: &str,
    claimed_worker_id: Option<&str>,
    row: &ExecutionDriverRow,
    allocation: Option<&DriverDecision>,
    unpin_automation: bool,
) -> Result<String> {
    let exec_kind: ExecutionKind = row.exec_kind_raw.parse().map_err(|err| {
        anyhow::anyhow!(
            "execution {execution_id} has unrecognised kind {:?}: {err}",
            row.exec_kind_raw
        )
    })?;
    // Before a worker slot is claimed, pool-bound kinds resolve to their home
    // pool. Once a slot exists, the caller used its actual policy instead: a
    // spill into an ordinary worker must honour the row's own driver.
    if claimed_worker_id.is_none()
        && let Some(pool_driver) = boss_engine_storage_values::pool_policy::pool_driver_slug_for_execution_kind_with(
            &exec_kind,
            unpin_automation,
        )
    {
        return Ok(pool_driver.to_owned());
    }

    // Precedence: a LIVE explicit pin (`tasks.driver`, then
    // `products.default_driver`) that clears the capability gate for this
    // execution → the recorded traffic-allocation decision → the ordinary
    // default resolution.
    //
    // The pins are read fresh rather than taken from the recorded decision on
    // purpose. An operator can pin a driver on a row after its execution row
    // already exists but before it dispatches, and that must still win when
    // the gate accepts it — "an explicit driver on the row always wins" is
    // about the row, not about the instant the execution was created.
    // Allocation is revalidated at claim and launch composition (see
    // `work::driver_allocation`). Hook reads use that saved decision so split
    // changes do not reroute a running worker.
    //
    // A pin the gate refuses for this execution kind is dropped here exactly
    // as at spawn: honouring it would point the events-socket normaliser at a
    // driver the worker never ran.
    //
    // Design/Investigation tier rows are NOT exempted from pin honouring here:
    // `decide_execution_driver` and `resolve_spawn_config_in` both honour a
    // live `tasks.driver` / `products.default_driver` pin for tier rows too
    // (subject to the same capability gate, plus — for a product default — a
    // dedicated tier model, mirrored below via
    // `driver_has_design_investigation_model`), so suppressing the pin here
    // would point the events-socket normaliser at a driver the worker never
    // ran on.
    let task_kind: Option<TaskKind> = row.task_kind_raw.parse().ok();
    let reasoning = row
        .reasoning_raw
        .as_deref()
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse().ok());
    let design_or_investigation_tier =
        boss_engine_effort::is_design_or_investigation_tier(task_kind.as_ref(), reasoning);
    if let Some((pinned, _source)) = resolve_honourable_pin(
        row.task_driver.as_deref(),
        row.product_default_driver.as_deref(),
        task_kind.as_ref(),
        &exec_kind,
        design_or_investigation_tier,
    ) {
        return Ok(pinned.to_owned());
    }
    // Allocation and capability decisions route. An `explicit` one is an audit
    // record of a pin that the branch above reads live, so honouring it here
    // would resurrect a removed pin.
    if let Some(allocated) = allocation
        .filter(|d| {
            matches!(
                d.reason,
                REASON_ALLOCATION
                    | REASON_ALLOCATION_OVERFLOW
                    | REASON_TRIAL
                    | REASON_CAPABILITY
                    | REASON_LEGACY_PERCENTAGE
            )
        })
        .and_then(|d| d.driver.clone())
    {
        // Compatibility for workers launched before allocation revalidation:
        // the old spawn resolver substituted the default for an allocated
        // driver without a tier model. New launches persist an eligible
        // allocation first.
        if design_or_investigation_tier && !driver_has_design_investigation_model(&allocated) {
            return Ok(boss_engine_effort::ENGINE_DEFAULT_DRIVER.to_owned());
        }
        return Ok(allocated);
    }
    // No honourable pin and no allocation (an ineligible row, a pin the gate
    // refused, or an execution created before this feature landed) — resolves
    // through the ordinary default chain. When a pin was dropped above it is
    // deliberately not re-fed into `resolve_driver`, which would re-honour it.
    let honourable_task = row.task_driver.as_deref().filter(|s| {
        !s.trim().is_empty()
            && task_kind
                .as_ref()
                .is_none_or(|tk| driver_clears_dispatch_gate(s, tk, &exec_kind))
    });
    let honourable_product = row.product_default_driver.as_deref().filter(|s| {
        !s.trim().is_empty()
            && task_kind
                .as_ref()
                .is_none_or(|tk| driver_clears_dispatch_gate(s, tk, &exec_kind))
    });
    Ok(boss_engine_effort::resolve_driver(honourable_task, honourable_product))
}

fn resolve_taskless_driver(
    claimed_worker_id: Option<&str>,
    kind: ExecutionKind,
    work_item_id: String,
    launched_driver: Option<String>,
    is_launched: bool,
    unpin_automation: bool,
) -> ResolvedDriverSlug {
    match kind {
        ExecutionKind::AnswerAgent => ResolvedDriverSlug::AnswerAgent { work_item_id },
        // Fixed driver pin, never resolved per-comment/per-product like
        // `AnswerAgent` above: a `pr_review_guide` execution always
        // dispatches on `codex` (the enforced Astra profile) or does not
        // dispatch at all — see `resolve_review_guide_spawn_config`.
        ExecutionKind::PrReviewGuide => ResolvedDriverSlug::Slug(Some(REVIEW_GUIDE_DRIVER.to_owned())),
        // A triage execution has no task row to supply a pin/allocation
        // ladder. Once launched, its frozen launch driver always wins across
        // kill-switch toggles. Before launch, an unclaimed triage row honours
        // the restored Claude pin when the kill switch is off; otherwise it
        // uses the driver stamped from traffic allocation at insert.
        ExecutionKind::AutomationTriage => {
            if !is_launched
                && claimed_worker_id.is_none()
                && let Some(pool_driver) =
                    boss_engine_storage_values::pool_policy::pool_driver_slug_for_execution_kind_with(
                        &kind,
                        unpin_automation,
                    )
            {
                ResolvedDriverSlug::Slug(Some(pool_driver.to_owned()))
            } else {
                ResolvedDriverSlug::Slug(launched_driver)
            }
        }
        // Unclaimed review-pool kinds still resolve to the home pool's
        // fixed driver so hook events before a slot exists use the same
        // dialect spawn will. Claimed slots already took the pool-policy
        // short-circuit above.
        kind if claimed_worker_id.is_none()
            && boss_engine_storage_values::pool_policy::kind_always_dispatches_on_pool_driver_with(
                &kind,
                unpin_automation,
            ) =>
        {
            ResolvedDriverSlug::Slug(
                boss_engine_storage_values::pool_policy::pool_driver_slug_for_execution_kind_with(
                    &kind,
                    unpin_automation,
                )
                .map(str::to_owned),
            )
        }
        _ => ResolvedDriverSlug::Slug(None),
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Resolve the driver slug for `execution_id`'s worker, applying the
    /// same precedence used at spawn time. A claimed worker slot is the
    /// authoritative pool-dispatch input; before a slot exists this mirrors
    /// [`crate::driver_allocation::decide_execution_driver`]'s durable
    /// row decision and home-pool handling:
    ///
    /// 1. A review-batch member execution resolves to its member row's
    ///    `requested_driver`. The batch's durable member policy — not the
    ///    review pool's fixed driver — is what `compose_worker_spawn`
    ///    launches a leaf on (`resolve_batch_reviewer_spawn`), so the
    ///    `agy`, `codex` and `grok` leaves of a fan-out batch run on a `review-N`
    ///    slot whose pool policy says `claude`. Resolving them through the
    ///    pool policy pointed the events-socket normaliser at the wrong
    ///    dialect: every hook event a Grok leaf sent was rejected with
    ///    `MissingField("session_id")` (its payload carries `sessionId`),
    ///    the leaf never produced a decoded `Stop`, and its pane ran on
    ///    after the review was delivered. The member row is written in the
    ///    same transaction as the leaf's execution row, so it is present
    ///    before any hook can arrive.
    /// 2. A launched execution (non-empty `work_executions.model`) on an
    ///    `auto-worker-N` slot resolves to its frozen launch driver. That
    ///    stamp wins over a live pin, a recorded allocation, and the
    ///    `unpin_automation_triage` kill switch, so in-flight and historical
    ///    auto-pool runs keep the driver they actually started with across
    ///    upgrades and flag toggles while `review-N` and `worker-N` slots
    ///    preserve their live-policy resolution contract.
    /// 3. A claimed review-pool worker slot resolves to that pool's
    ///    fixed driver via [`boss_engine_storage_values::pool_policy::pool_dispatch_policy_for_worker_id_with`].
    ///    A claimed ordinary `worker-N` slot has no pool policy. A claimed
    ///    `auto-worker-N` slot has none while `unpin_automation_triage` is
    ///    on, and restores the Claude/Opus pin when that flag is off.
    /// 4. Before a worker slot is claimed, `pr_review` resolves to the
    ///    review pool's fixed driver. `automation_triage` uses the driver
    ///    stamped at insert (traffic allocation) while unpinned, or Claude
    ///    when the kill switch is off.
    /// 5. A live pin (`tasks.driver`, then `products.default_driver`) that
    ///    clears the capability gate for this execution kind.
    /// 6. A recorded traffic-allocation decision.
    /// 7. [`boss_engine_effort::ENGINE_DEFAULT_DRIVER`] via
    ///    [`boss_engine_effort::resolve_driver`].
    ///
    /// Returns `Ok(None)` only when the execution row itself cannot be found,
    /// or when it binds to a work item this cannot resolve a driver for (a
    /// Product/Project execution) — the caller then skips rather than
    /// guessing a driver. A task whose `product_id` has no matching `products`
    /// row (a data-integrity problem) still resolves via the task's own
    /// `driver` or the engine default — it is not conflated with the
    /// "no task" case, since `products` is `LEFT JOIN`ed.
    ///
    /// An `answer_agent` execution binds to a `work_comments.id`, so the
    /// `tasks` join can never match it; see
    /// [`Self::answer_agent_driver_slug`] for how it resolves instead.
    /// An `automation_triage` execution binds to an automation id; the
    /// non-task path returns the driver stamped at insert or spawn.
    pub fn get_execution_driver_slug(&self, execution_id: &str) -> Result<Option<String>> {
        // Resolve inside a single connection hold so inbound hook connections
        // do not acquire and release the shared `WorkDb` mutex three separate
        // times per hook event. Released before `answer_agent_driver_slug`,
        // which takes its own connection holds on the rare `answer_agent` path.
        let (claimed_worker_id, binding, unpin_automation) = {
            let conn = self.connect()?;
            let member_driver = crate::review_batches::member_for_execution_in(&conn, execution_id)?
                .map(|member| member.requested_driver);
            if let Some(requested_driver) = member_driver {
                return Ok(Some(requested_driver));
            }

            let claimed_worker_id = crate::run_rows::latest_run_agent_id_for_execution_in(&conn, execution_id)?;
            let unpin_automation = crate::driver_allocation::unpin_automation_triage_enabled(&conn)?;
            if is_automation_pool_worker(claimed_worker_id.as_deref()) {
                let launched: Option<(Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT driver, model FROM work_executions WHERE id = ?1",
                        [execution_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((driver, model)) = launched.as_ref()
                    && let Some(slug) = launched_driver_from_columns(driver.as_deref(), model.as_deref())
                {
                    return Ok(Some(slug));
                }
            }
            if let Some(pool_driver) = claimed_worker_pool_driver(claimed_worker_id.as_deref(), unpin_automation) {
                return Ok(Some(pool_driver));
            }

            // `e.kind` and `t.kind` are needed up front: pool-bound executions
            // short-circuit to the pool driver before any row pin can win, and
            // a pin that fails the capability gate for this execution kind
            // must yield (same substitution the spawn path applies).
            let row: Option<ExecutionDriverRow> = {
                let mut stmt = conn.prepare_cached(
                    "SELECT e.kind, t.kind, t.driver, t.reasoning, p.default_driver
                       FROM work_executions e
                       JOIN tasks t ON t.id = e.work_item_id
                       LEFT JOIN products p ON p.id = t.product_id
                      WHERE e.id = ?1",
                )?;
                stmt.query_row([execution_id], |row| {
                    Ok(ExecutionDriverRow {
                        exec_kind_raw: row.get(0)?,
                        task_kind_raw: row.get(1)?,
                        task_driver: row.get(2)?,
                        reasoning_raw: row.get(3)?,
                        product_default_driver: row.get(4)?,
                    })
                })
                .optional()?
            };
            if let Some(row) = row {
                let allocation = get_execution_driver_decision_conn(&conn, execution_id)?;
                return Ok(Some(resolve_task_bound_driver(
                    execution_id,
                    claimed_worker_id.as_deref(),
                    &row,
                    allocation.as_ref(),
                    unpin_automation,
                )?));
            }

            // No `tasks` row. Either the execution does not exist at all, or it
            // is one of the kinds that binds to something other than a task.
            let binding = query_execution(&conn, execution_id)?.map(|execution| {
                let is_launched = execution.model.as_deref().is_some_and(|model| !model.is_empty());
                (execution.kind, execution.work_item_id, execution.driver, is_launched)
            });
            (claimed_worker_id, binding, unpin_automation)
        };
        let Some((kind, work_item_id, launched_driver, is_launched)) = binding else {
            return Ok(None);
        };
        match resolve_taskless_driver(
            claimed_worker_id.as_deref(),
            kind,
            work_item_id,
            launched_driver,
            is_launched,
            unpin_automation,
        ) {
            ResolvedDriverSlug::Slug(slug) => Ok(slug),
            ResolvedDriverSlug::AnswerAgent { work_item_id } => Ok(Some(self.answer_agent_driver_slug(&work_item_id))),
        }
    }

    /// Resolve drivers for many executions in a handful of queries rather than
    /// one [`Self::get_execution_driver_slug`] round-trip each. Same precedence
    /// as the single-id path. An unrecognised `kind` on one row is logged and
    /// recorded as `None` so a single bad execution cannot fail a usage window.
    pub(crate) fn get_execution_driver_slugs_lenient(
        &self,
        execution_ids: &[&str],
    ) -> Result<HashMap<String, Option<String>>> {
        let mut unique: Vec<&str> = execution_ids.iter().copied().filter(|id| !id.is_empty()).collect();
        unique.sort_unstable();
        unique.dedup();
        if unique.is_empty() {
            return Ok(HashMap::new());
        }
        let id_json = query_ensure::id_array(&unique);

        let mut review_drivers: HashMap<String, String> = HashMap::new();
        let mut claimed_agents: HashMap<String, Option<String>> = HashMap::new();
        let mut launched_drivers: HashMap<String, String> = HashMap::new();
        let mut task_bound: HashMap<String, ExecutionDriverRow> = HashMap::new();
        let mut taskless: HashMap<String, (String, String, Option<String>)> = HashMap::new();
        let mut decisions: HashMap<String, DriverDecision> = HashMap::new();

        let unpin_automation = {
            let conn = self.connect()?;
            let unpin_automation = crate::driver_allocation::unpin_automation_triage_enabled(&conn)?;
            let mut stmt = conn.prepare(
                "SELECT execution_id, requested_driver
                 FROM pr_review_batch_members
                 WHERE execution_id IN (SELECT value FROM json_each(?1))",
            )?;
            let rows = stmt.query_map([&id_json], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, driver) = row?;
                review_drivers.insert(id, driver);
            }

            let mut stmt = conn.prepare(&format!(
                "SELECT execution_id, agent_id FROM (
                     SELECT execution_id, agent_id,
                            ROW_NUMBER() OVER (
                              PARTITION BY execution_id
                              ORDER BY {}
                            ) AS rn
                     FROM work_runs
                     WHERE execution_id IN (SELECT value FROM json_each(?1))
                 )
                 WHERE rn = 1",
                crate::run_rows::HOOK_RUN_ORDER_BY
            ))?;
            let rows = stmt.query_map([&id_json], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for row in rows {
                let (id, agent_id) = row?;
                claimed_agents.insert(id, agent_id);
            }

            let mut stmt = conn.prepare(
                "SELECT e.id, e.kind, t.kind, t.driver, t.reasoning, p.default_driver,
                        e.work_item_id, e.driver, e.model
                   FROM work_executions e
                   LEFT JOIN tasks t ON t.id = e.work_item_id
                   LEFT JOIN products p ON p.id = t.product_id
                  WHERE e.id IN (SELECT value FROM json_each(?1))",
            )?;
            let rows = stmt.query_map([&id_json], |row| {
                let id: String = row.get(0)?;
                let exec_kind_raw: String = row.get(1)?;
                let task_kind_raw: Option<String> = row.get(2)?;
                let task_driver: Option<String> = row.get(3)?;
                let reasoning_raw: Option<String> = row.get(4)?;
                let product_default_driver: Option<String> = row.get(5)?;
                let work_item_id: String = row.get(6)?;
                let launched_driver: Option<String> = row.get(7)?;
                let launched_model: Option<String> = row.get(8)?;
                Ok((
                    id,
                    exec_kind_raw,
                    task_kind_raw,
                    task_driver,
                    reasoning_raw,
                    product_default_driver,
                    work_item_id,
                    launched_driver,
                    launched_model,
                ))
            })?;
            for row in rows {
                let (
                    id,
                    exec_kind_raw,
                    task_kind_raw,
                    task_driver,
                    reasoning_raw,
                    product_default_driver,
                    work_item_id,
                    launched_driver,
                    launched_model,
                ) = row?;
                if let Some(slug) = launched_driver_from_columns(launched_driver.as_deref(), launched_model.as_deref())
                {
                    launched_drivers.insert(id.clone(), slug);
                }
                if let Some(task_kind_raw) = task_kind_raw {
                    task_bound.insert(
                        id,
                        ExecutionDriverRow {
                            exec_kind_raw,
                            task_kind_raw,
                            task_driver,
                            reasoning_raw,
                            product_default_driver,
                        },
                    );
                } else {
                    taskless.insert(id, (exec_kind_raw, work_item_id, launched_driver));
                }
            }

            let mut stmt = conn.prepare(
                "SELECT execution_id, driver, reason, split_at_decision, model
                   FROM execution_driver_decisions
                  WHERE execution_id IN (SELECT value FROM json_each(?1))",
            )?;
            let rows = stmt.query_map([&id_json], |row| {
                let id: String = row.get(0)?;
                Ok((id, crate::driver_allocation::driver_decision_from_columns(row, 1)?))
            })?;
            for row in rows {
                let (id, decision) = row?;
                decisions.insert(id, decision);
            }
            unpin_automation
        };

        let mut out: HashMap<String, Option<String>> = HashMap::with_capacity(unique.len());
        let mut answer_agents: Vec<(String, String)> = Vec::new();
        for id in unique {
            if let Some(driver) = review_drivers.get(id) {
                out.insert(id.to_owned(), Some(driver.clone()));
                continue;
            }
            let claimed = claimed_agents.get(id).and_then(|v| v.as_deref());
            if is_automation_pool_worker(claimed)
                && let Some(driver) = launched_drivers.get(id)
            {
                out.insert(id.to_owned(), Some(driver.clone()));
                continue;
            }
            if let Some(pool_driver) = claimed_worker_pool_driver(claimed, unpin_automation) {
                out.insert(id.to_owned(), Some(pool_driver));
                continue;
            }
            if let Some(row) = task_bound.get(id) {
                match resolve_task_bound_driver(id, claimed, row, decisions.get(id), unpin_automation) {
                    Ok(slug) => {
                        out.insert(id.to_owned(), Some(slug));
                    }
                    Err(err) => {
                        tracing::warn!(
                            execution_id = %id,
                            error = %format!("{err:#}"),
                            "failed to resolve driver for usage report execution; leaving unknown"
                        );
                        out.insert(id.to_owned(), None);
                    }
                }
                continue;
            }
            let Some((kind_raw, work_item_id, launched_driver)) = taskless.remove(id) else {
                out.insert(id.to_owned(), None);
                continue;
            };
            let kind: ExecutionKind = match kind_raw.parse() {
                Ok(kind) => kind,
                Err(err) => {
                    tracing::warn!(
                        execution_id = %id,
                        error = %format!(
                            "execution {id} has unrecognised kind {kind_raw:?}: {err}"
                        ),
                        "failed to resolve driver for usage report execution; leaving unknown"
                    );
                    out.insert(id.to_owned(), None);
                    continue;
                }
            };
            let is_launched = launched_drivers.contains_key(id);
            match resolve_taskless_driver(
                claimed,
                kind,
                work_item_id,
                launched_driver,
                is_launched,
                unpin_automation,
            ) {
                ResolvedDriverSlug::Slug(slug) => {
                    out.insert(id.to_owned(), slug);
                }
                ResolvedDriverSlug::AnswerAgent { work_item_id } => {
                    answer_agents.push((id.to_owned(), work_item_id));
                }
            }
        }
        for (id, comment_id) in answer_agents {
            out.insert(id, Some(self.answer_agent_driver_slug(&comment_id)));
        }
        Ok(out)
    }

    /// The driver slug an `answer_agent` execution's worker was spawned with,
    /// resolved from the comment it is bound to.
    ///
    /// This mirrors the spawn path exactly rather than inventing a second
    /// precedence. `ExecutionCoordinator::synthetic_answer_agent_work_item`
    /// builds an in-memory `Chore` for the comment whose `product_id` is the
    /// comment's *doc owner* task's product and whose own `driver` field is
    /// unset; `runner::worker_spawn` then resolves the spawn driver from that
    /// synthetic item — i.e. `resolve_driver(None, product.default_driver)`.
    /// So the doc-owner task's own `driver` column is deliberately NOT
    /// consulted here: the worker was not spawned with it.
    ///
    /// Never fails to a `None`. An answer-agent execution whose comment, doc
    /// owner, or product no longer resolves still gets the engine default —
    /// the same value the spawn path would have landed on with no product
    /// override — because returning `None` here makes the events socket drop
    /// every hook event the worker sends, and the run's only completion signal
    /// (`finalize_answer_agent`, driven by the driver turn boundary) rides on
    /// those events. A wrong-but-decodable driver surfaces as a normalise
    /// error on one event; no driver at all strands the worker forever.
    ///
    /// MUST NOT be called while a pooled connection is held: every hop below
    /// takes the same connection lock, and that lock is not reentrant.
    fn answer_agent_driver_slug(&self, comment_id: &str) -> String {
        // Spawn yields a product default the capability gate refuses, so this
        // must too, or hook events are decoded with a driver that never ran.
        let product_default_driver = self
            .answer_agent_product_default_driver(comment_id)
            .filter(|driver| driver_clears_dispatch_gate(driver.trim(), &TaskKind::Chore, &ExecutionKind::AnswerAgent));
        boss_engine_effort::resolve_driver(None, product_default_driver.as_deref())
    }

    /// The driver frozen onto this execution at spawn
    /// (`work_executions.driver` together with a non-empty `model`).
    /// Distinct from the allocator's stamp on `work_executions.driver`,
    /// which is written as soon as a driver is picked so a pre-start
    /// failure still lists under `--driver`, and from
    /// [`Self::get_execution_driver_slug`]'s live-pin resolution.
    ///
    /// A pin change (`tasks.driver` / `products.default_driver`) applied
    /// after a worker has already launched must not retroactively change
    /// which process the engine expects to see in that worker's PTY — the
    /// pane-input boundary needs "which driver this run launched with",
    /// not "which driver would be chosen if dispatched right now".
    /// Returns `Ok(None)` when the execution row is missing, no driver
    /// has been allocated, or spawn has not yet written the launch tuple.
    pub fn launched_driver_slug(&self, execution_id: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT driver FROM work_executions WHERE id = ?1 AND model IS NOT NULL AND model != '' AND driver != ''",
            [execution_id], |row| row.get::<_, Option<String>>(0),
        ).optional()?.flatten())
    }

    /// `products.default_driver` for the product owning the document
    /// `comment_id` was left on, or `None` when any hop no longer resolves
    /// (comment deleted mid-flight, doc pointer moved, product gone). Every
    /// hop degrades to `None` rather than an error — see
    /// [`Self::answer_agent_driver_slug`] for why this must not fail.
    fn answer_agent_product_default_driver(&self, comment_id: &str) -> Option<String> {
        let conn = self.connect().ok()?;
        answer_agent_owner_product_on(&conn, comment_id)
            .ok()
            .flatten()?
            .default_driver
    }
}

/// The product owning the document `comment_id` was left on, which an answer
/// agent for that comment runs under. `None` when a hop no longer resolves.
pub(crate) fn answer_agent_owner_product_on(conn: &Connection, comment_id: &str) -> Result<Option<Product>> {
    let Some(comment) = crate::comments::query_comment(conn, comment_id)? else {
        return Ok(None);
    };
    let Some(target) =
        crate::feedback_target::resolve_feedback_target_on(conn, &comment.artifact_kind, &comment.artifact_id)?
    else {
        return Ok(None);
    };
    let Some(owner) = query_task(conn, target.owner_task_id())?.filter(|task| task.deleted_at.is_none()) else {
        return Ok(None);
    };
    query_product(conn, &owner.product_id)
}

#[cfg(test)]
mod tests {
    use crate::test_support::{
        create_ready_chore_execution, create_test_chore, create_test_product, create_test_product_named, open_db,
    };
    use crate::{CreateCommentInput, WorkDb, WorkDbTestCreators, WorkItemPatch};

    const DOC_REPO: &str = "git@github.com:spinyfin/mono.git";
    const DOC_ARTIFACT: &str = "pr_doc:git@github.com:spinyfin/mono.git:main:docs/design.md";

    /// A `question` comment on a doc owned by an investigation task, plus the
    /// bound `answer_agent` execution — the shape whose `work_item_id` is a
    /// `work_comments.id` rather than a `tasks.id`. Returns the execution id.
    fn answer_agent_execution(db: &WorkDb, product_id: &str) -> String {
        let investigation = db
            .create_investigation(
                boss_protocol::CreateInvestigationInput::builder()
                    .product_id(product_id.to_owned())
                    .name("Investigate the thing")
                    .build(),
            )
            .unwrap();
        db.set_task_doc_pointer(&investigation.id, Some(DOC_REPO), Some("main"), Some("docs/design.md"))
            .unwrap();
        let comment = db
            .create_comment(CreateCommentInput {
                artifact_kind: "pr_doc".to_owned(),
                artifact_id: DOC_ARTIFACT.to_owned(),
                doc_version: "v1".to_owned(),
                anchor: boss_protocol::CommentAnchor {
                    exact: "the quoted text".to_owned(),
                    prefix: String::new(),
                    suffix: String::new(),
                },
                body: "why does this retry three times?".to_owned(),
                author: "operator".to_owned(),
                plain_text_projection_version: 0,
            })
            .unwrap();
        db.create_answer_agent_execution(&comment.id, DOC_REPO).unwrap().id
    }

    /// Regression: an `answer_agent` execution binds to a comment, so the
    /// `tasks` join finds nothing. Before this resolved, the events socket
    /// rejected EVERY hook connection from an answer-agent worker with
    /// `UnresolvedDriver` — including the turn boundary `finalize_answer_agent`
    /// rides on, so the execution never left `waiting_human` and held its
    /// worker slot until a human stopped the pane.
    #[test]
    fn answer_agent_execution_resolves_its_doc_owner_products_driver() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        db.update_work_item(
            &product.id,
            WorkItemPatch {
                default_driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution_id = answer_agent_execution(&db, &product.id);

        assert_eq!(
            db.get_execution_driver_slug(&execution_id).unwrap(),
            Some("codex".to_owned()),
        );
    }

    #[test]
    fn answer_agent_execution_filters_refused_bedrock_product_default() {
        let _harness = boss_engine_driver::test_support::bedrock_opencode_override(true);
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        db.update_work_item(
            &product.id,
            WorkItemPatch {
                default_driver: Some("bedrock".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution_id = answer_agent_execution(&db, &product.id);

        assert_eq!(
            db.get_execution_driver_slug(&execution_id).unwrap(),
            Some(boss_engine_effort::ENGINE_DEFAULT_DRIVER.to_owned()),
        );

        let _gate = boss_engine_driver::test_support::restricted_posture_gate_override(false);
        assert_eq!(
            db.get_execution_driver_slug(&execution_id).unwrap(),
            Some("bedrock".to_owned()),
        );
    }

    /// Regression: when a task is pinned to a driver the capability gate
    /// refuses for `ExecutionKind::Progression` (`bedrock` with opencode on)
    /// while its product default is eligible (`codex`) and the traffic split
    /// selects a third driver (`claude`), allocation and both the single and
    /// batch hook lookups must fall through to the product default (`codex`),
    /// matching `yield_pins_that_fail_capability_gate` at spawn.
    #[test]
    fn refused_bedrock_task_pin_falls_through_to_eligible_product_pin() {
        use boss_protocol::{
            CreateExecutionInput, DRIVER_SLUG_CODEX, DriverTrafficSplit, ExecutionKind, ExecutionStatus,
        };

        let _harness = boss_engine_driver::test_support::bedrock_opencode_override(true);
        let (_dir, db) = open_db();
        // Force the traffic split to pick claude (the third driver).
        db.set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        let product = create_test_product(&db);
        db.update_work_item(
            &product.id,
            WorkItemPatch {
                default_driver: Some(DRIVER_SLUG_CODEX.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let chore = create_test_chore(&db, &product.id, "bedrock task pin with codex product default");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some("bedrock".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::Progression)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(
            decision.driver.as_deref(),
            Some(DRIVER_SLUG_CODEX),
            "allocation must fall through from refused bedrock task pin to eligible codex product default",
        );
        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
            Some(DRIVER_SLUG_CODEX),
            "single hook lookup must agree with allocation and spawn",
        );
        let batch = db.get_execution_driver_slugs_lenient(&[&execution.id]).unwrap();
        assert_eq!(
            batch.get(&execution.id).cloned().flatten().as_deref(),
            Some(DRIVER_SLUG_CODEX),
            "batch hook lookup must agree with allocation, single lookup and spawn",
        );
    }

    #[test]
    fn answer_agent_execution_with_no_product_override_resolves_the_engine_default() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let execution_id = answer_agent_execution(&db, &product.id);

        assert_eq!(
            db.get_execution_driver_slug(&execution_id).unwrap(),
            Some(boss_engine_effort::ENGINE_DEFAULT_DRIVER.to_owned()),
        );
    }

    /// A comment that vanished mid-flight must still resolve a driver: a
    /// `None` here would drop the worker's hook events, which is the exact
    /// failure this whole path exists to prevent.
    #[test]
    fn answer_agent_execution_whose_comment_is_gone_still_resolves_the_engine_default() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let execution_id = answer_agent_execution(&db, &product.id);
        let comment_id = db.get_execution(&execution_id).unwrap().work_item_id;
        let conn = db.connect().unwrap();
        conn.execute("DELETE FROM work_comments WHERE id = ?1", [&comment_id])
            .unwrap();
        drop(conn);

        assert_eq!(
            db.get_execution_driver_slug(&execution_id).unwrap(),
            Some(boss_engine_effort::ENGINE_DEFAULT_DRIVER.to_owned()),
        );
    }

    #[test]
    fn unknown_execution_resolves_to_none() {
        let (_dir, db) = open_db();
        assert_eq!(db.get_execution_driver_slug("exec_missing").unwrap(), None);
    }

    /// A Design row with a live `tasks.driver = codex` pin must resolve to
    /// `codex` at lookup, matching what `resolve_spawn_config_in` actually
    /// spawns the worker on: `codex`'s `ModelMenu::design_investigation_model`
    /// is `Some("gpt-6-astra")`, so the pin clears both the capability gate
    /// and the tier model requirement. Before this fixed, the tier gating
    /// suppressed the pin here and fell through to the engine default
    /// (`claude`) — pointing the events-socket normaliser at a driver the
    /// worker never ran on.
    #[test]
    fn design_row_with_codex_task_pin_resolves_codex_matching_spawn() {
        use boss_protocol::{DRIVER_SLUG_CODEX, TaskKind};

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "design with codex pin");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some(DRIVER_SLUG_CODEX.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET kind = ?1 WHERE id = ?2",
                rusqlite::params![TaskKind::Design.as_str(), &chore.id],
            )
            .unwrap();
        }
        let execution = create_ready_chore_execution(&db, &chore.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(
            decision.driver.as_deref(),
            Some(DRIVER_SLUG_CODEX),
            "sanity: the row must actually record an explicit codex pin",
        );

        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
            Some(DRIVER_SLUG_CODEX),
            "live lookup must match the pin the worker actually spawned on",
        );
    }

    /// Legacy workers may retain a Grok decision even though the old spawn
    /// resolver substituted the default for their design/investigation tier.
    /// Preserve hook routing for those workers; new launches revalidate first.
    #[test]
    fn tier_row_with_recorded_grok_allocation_resolves_engine_default() {
        use boss_protocol::{DRIVER_SLUG_GROK, DriverTrafficSplit};

        let (_dir, db) = open_db();
        db.set_driver_traffic_split(DriverTrafficSplit::new(100, 0, 0, 0))
            .unwrap();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "later became a tier row");
        let execution = create_ready_chore_execution(&db, &chore.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(
            decision.driver.as_deref(),
            Some(DRIVER_SLUG_GROK),
            "sanity: the ordinary row must have allocated to grok under a grok-only split",
        );

        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                reasoning: Some("investigation".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap(),
            Some(boss_engine_effort::ENGINE_DEFAULT_DRIVER.to_owned()),
            "a tier row's frozen grok allocation must resolve the engine default, not grok verbatim",
        );
    }

    #[test]
    fn falls_back_to_product_default_driver_when_task_has_none() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        db.update_work_item(
            &product.id,
            WorkItemPatch {
                default_driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let chore = create_test_chore(&db, &product.id, "test chore");
        let execution = create_ready_chore_execution(&db, &chore.id);

        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap(),
            Some("codex".to_owned()),
        );
    }

    #[test]
    fn task_driver_override_wins_over_product_default() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        db.update_work_item(
            &product.id,
            WorkItemPatch {
                default_driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let chore = create_test_chore(&db, &product.id, "test chore");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some("copilot".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = create_ready_chore_execution(&db, &chore.id);

        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap(),
            Some("copilot".to_owned()),
        );
    }

    #[test]
    fn task_with_missing_product_row_still_resolves_via_task_driver_or_engine_default() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "test chore");
        let execution = create_ready_chore_execution(&db, &chore.id);

        // Drop the parent product behind FK enforcement, simulating the
        // data-integrity problem of a task whose product_id row no longer
        // exists. The LEFT JOIN must still resolve a driver rather than
        // silently dropping the dispatch (see driver_lookup module docs).
        let conn = db.connect().unwrap();
        conn.pragma_update(None, "foreign_keys", false).unwrap();
        conn.execute("DELETE FROM products WHERE id = ?1", [&product.id])
            .unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        drop(conn);

        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap(),
            Some(boss_engine_effort::ENGINE_DEFAULT_DRIVER.to_owned()),
        );
    }

    #[test]
    fn no_driver_set_anywhere_falls_back_to_engine_default() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "test chore");
        let execution = create_ready_chore_execution(&db, &chore.id);

        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap(),
            Some(boss_engine_effort::ENGINE_DEFAULT_DRIVER.to_owned()),
        );
    }

    /// A `pr_review` execution's `work_item_id` is the producing task, so the
    /// tasks join matches and used to return that row's live pin — selecting
    /// the wrong normaliser for the Claude reviewer worker. Pool-bound kinds
    /// must short-circuit to the pool driver before any row pin wins.
    #[test]
    fn pr_review_execution_resolves_the_pool_driver_not_the_reviewed_rows_pin() {
        use boss_protocol::{CreateExecutionInput, DRIVER_SLUG_CODEX, ExecutionKind, ExecutionStatus};

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "reviewed chore");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some(DRIVER_SLUG_CODEX.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();

        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
            Some("claude"),
            "pr_review must resolve the review-pool driver, not the producing row's codex pin",
        );
    }

    /// Build a pre-merge fan-out batch and return its two leaf executions
    /// paired with the driver each member row requested (claude, codex —
    /// `leaf_member_inputs`' fixed role policy).
    fn fan_out_batch_leaves(db: &WorkDb, cycle_root_id: &str) -> Vec<(boss_protocol::WorkExecution, String)> {
        use crate::{ReviewBatchCreateInput, ReviewBatchDispatch};
        use boss_protocol::{ReviewBatchPhase, ReviewClassification, ReviewLanguageBucket, ReviewProfile};

        let classification = ReviewClassification::builder()
            .changed_files(vec!["tools/boss/engine/core/src/work/driver_lookup.rs".to_owned()])
            .complexity_flags(vec![])
            .has_production_code(true)
            .metadata_missing(vec![])
            .production_languages(vec![ReviewLanguageBucket::Rust])
            .profile(ReviewProfile::Standard)
            .subsystem_buckets(vec!["tools/boss/engine".to_owned()])
            .additions(10)
            .deletions(2)
            .build();
        let input = ReviewBatchCreateInput::builder()
            .cycle_root_id(cycle_root_id.to_owned())
            .base_sha("base-sha")
            .classification(classification)
            .phase(ReviewBatchPhase::PreMerge)
            .pr_number(42)
            .pr_url("https://github.com/example/repo/pull/42")
            .target_sha("head-sha")
            .build();
        let executions = match db
            .create_pre_merge_review_batch(input, "https://github.com/example/repo")
            .unwrap()
        {
            ReviewBatchDispatch::Created { executions, .. } => executions,
            other => panic!("expected a newly-created review batch, got {other:?}"),
        };
        executions
            .into_iter()
            .map(|execution| {
                let member = db
                    .review_batch_member_for_execution(&execution.id)
                    .unwrap()
                    .expect("every batch leaf has a member row");
                (execution, member.requested_driver)
            })
            .collect()
    }

    /// Regression for the grok review-batch leaves that emitted no decoded
    /// hook events: a fan-out batch leaf is a `pr_review` execution that
    /// spawns on the driver its member row requested, but the lookup
    /// resolved it through the review pool's fixed driver instead — before a
    /// slot was claimed via the `pr_review` home-pool rule, and after via the
    /// `review-N` slot's pool policy. Both paths said `claude` for the
    /// `codex` and `grok` leaves, so every Grok leaf hook payload was
    /// normalised as Claude and dropped with `MissingField("session_id")`.
    /// The member row must win on both paths, for every leaf.
    #[test]
    fn review_batch_leaf_resolves_its_member_rows_driver_not_the_review_pools() {
        use boss_protocol::CreateRunInput;

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let cycle_root = crate::test_support::create_test_chore_manual(&db, &product.id, "review target");
        let leaves = fan_out_batch_leaves(&db, &cycle_root.id);
        assert_eq!(
            leaves.iter().map(|(_, driver)| driver.as_str()).collect::<Vec<_>>(),
            vec!["claude", "codex"],
        );

        for (execution, requested_driver) in &leaves {
            assert_eq!(
                db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
                Some(requested_driver.as_str()),
                "before a slot is claimed, leaf {} must resolve its member row's driver",
                execution.id,
            );
        }

        // Every leaf runs on a review-pool slot, whose pool policy is the
        // fixed reviewer driver — exactly the input that used to win.
        for (index, (execution, requested_driver)) in leaves.iter().enumerate() {
            let run = db
                .create_run(CreateRunInput {
                    execution_id: execution.id.clone(),
                    agent_id: "review-pending".to_owned(),
                    status: Some("active".to_owned()),
                    error_text: None,
                    result_summary: None,
                    transcript_path: None,
                    artifacts_path: None,
                    started_at: Some("100".to_owned()),
                    finished_at: None,
                })
                .unwrap();
            db.set_run_agent_id(&run.id, &format!("review-{}", index + 1)).unwrap();
            assert_eq!(
                db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
                Some(requested_driver.as_str()),
                "on a claimed review-pool slot, leaf {} must resolve its member row's driver",
                execution.id,
            );
        }
    }

    /// The member-row rule is scoped to batch members: a legacy memberless
    /// `pr_review` execution on a review-pool slot still resolves the pool
    /// driver (the case `pr_review_execution_resolves_the_pool_driver_not_the_reviewed_rows_pin`
    /// pins before a slot exists).
    #[test]
    fn memberless_pr_review_on_a_review_slot_still_resolves_the_pool_driver() {
        use boss_protocol::{CreateExecutionInput, CreateRunInput, DRIVER_SLUG_CODEX, ExecutionKind, ExecutionStatus};

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "reviewed chore");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some(DRIVER_SLUG_CODEX.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let run = db
            .create_run(CreateRunInput {
                execution_id: execution.id.clone(),
                agent_id: "review-pending".to_owned(),
                status: Some("active".to_owned()),
                error_text: None,
                result_summary: None,
                transcript_path: None,
                artifacts_path: None,
                started_at: Some("100".to_owned()),
                finished_at: None,
            })
            .unwrap();
        db.set_run_agent_id(&run.id, "review-1").unwrap();

        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
            Some("claude"),
        );
    }

    /// An auto-worker run that actually launched Claude must keep that
    /// driver even when the live pin and recorded allocation name another
    /// driver. Launch evidence updates the decision's model, not its driver,
    /// so lookup must read `work_executions.driver` once `model` is set.
    #[test]
    fn launched_auto_worker_run_keeps_frozen_driver_when_pin_and_allocation_differ() {
        use boss_protocol::{CreateRunInput, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK};

        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let chore = create_test_chore(&db, &product.id, "automation-produced");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some(DRIVER_SLUG_GROK.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let execution = create_ready_chore_execution(&db, &chore.id);
        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
            Some(DRIVER_SLUG_GROK),
        );
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET driver = 'claude', model = 'opus' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        let run = db
            .create_run(CreateRunInput {
                execution_id: execution.id.clone(),
                agent_id: "auto-worker-1".to_owned(),
                status: Some("active".to_owned()),
                error_text: None,
                result_summary: None,
                transcript_path: None,
                artifacts_path: None,
                started_at: Some("100".to_owned()),
                finished_at: None,
            })
            .unwrap();
        db.set_run_agent_id(&run.id, "auto-worker-1").unwrap();
        db.set_metadata("unpin_automation_triage", "false").unwrap();

        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
            Some("claude"),
            "launched driver wins over the grok pin, the allocation, and the restored auto-worker pin"
        );
        let batch = db.get_execution_driver_slugs_lenient(&[&execution.id]).unwrap();
        assert_eq!(batch.get(&execution.id).cloned().flatten().as_deref(), Some("claude"));

        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET driver = ?1, model = NULL WHERE id = ?2",
                rusqlite::params![DRIVER_SLUG_CODEX, &execution.id],
            )
            .unwrap();
        assert_eq!(
            db.get_execution_driver_slug(&execution.id).unwrap().as_deref(),
            Some("claude"),
            "unlaunched auto-worker slot restores the Claude pin when the kill switch is off"
        );
    }

    #[test]
    fn batched_lookup_matches_single_id_lookup_for_mixed_executions() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        db.update_work_item(
            &product.id,
            WorkItemPatch {
                default_driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let chore = create_test_chore(&db, &product.id, "pinned chore");
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                driver: Some("copilot".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let pinned = create_ready_chore_execution(&db, &chore.id);
        let defaulted_chore = create_test_chore(&db, &product.id, "product default chore");
        let defaulted = create_ready_chore_execution(&db, &defaulted_chore.id);
        let answer = answer_agent_execution(&db, &product.id);
        let missing = "exec_missing";

        // Precedence branches the plain executions above do not reach: a
        // durable allocation decision, a run that claimed a review-pool slot
        // (with an older failed sibling to exercise the run ordering), and
        // review-batch members.
        // Under a product with no default driver and a task with no pin, so
        // the allocation decision is the only thing that can pick the driver.
        let unpinned_product = create_test_product_named(&db, "Unpinned");
        let allocated_chore = create_test_chore(&db, &unpinned_product.id, "allocated chore");
        let allocated = create_ready_chore_execution(&db, &allocated_chore.id);
        {
            let conn = db.connect().unwrap();
            crate::driver_allocation::record_execution_driver_decision(
                &conn,
                &allocated.id,
                &allocated_chore.id,
                &crate::driver_allocation::DriverDecision {
                    driver: Some("grok".to_owned()),
                    reason: crate::driver_allocation::REASON_ALLOCATION,
                    split_at_decision: None,
                    model: None,
                },
                "100",
                &[],
            )
            .unwrap();
        }
        // Pinned to codex: the preferred run (an unfinished one on the
        // review-1 pool slot, resolving the pool driver) is OLDER than a newer
        // failed run on worker-1 (which falls through to the codex pin), so
        // only the shared hook-run ordering yields the pool driver; a plain
        // newest-first pick would yield codex.
        let claimed_chore = create_test_chore(&db, &product.id, "claimed chore");
        db.update_work_item(
            &claimed_chore.id,
            WorkItemPatch {
                driver: Some("codex".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        let claimed = create_ready_chore_execution(&db, &claimed_chore.id);
        for (status, agent, created_at) in [("active", "review-pending", "100"), ("failed", "worker-1", "200")] {
            let run = db
                .create_run(
                    boss_protocol::CreateRunInput::builder()
                        .agent_id(agent)
                        .execution_id(claimed.id.as_str())
                        .status(status)
                        .build(),
                )
                .unwrap();
            if agent == "review-pending" {
                db.set_run_agent_id(&run.id, "review-1").unwrap();
            }
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_runs SET created_at = ?1 WHERE id = ?2",
                    rusqlite::params![created_at, run.id],
                )
                .unwrap();
        }
        let cycle_root = crate::test_support::create_test_chore_manual(&db, &product.id, "review target");
        let leaves = fan_out_batch_leaves(&db, &cycle_root.id);
        // A leaf that also claimed a review-pool slot: the member row must
        // still win over the slot's pool policy.
        let (leaf_execution, leaf_driver) = &leaves[1];
        let leaf_run = db
            .create_run(
                boss_protocol::CreateRunInput::builder()
                    .agent_id("review-pending")
                    .execution_id(leaf_execution.id.as_str())
                    .status("active")
                    .build(),
            )
            .unwrap();
        db.set_run_agent_id(&leaf_run.id, "review-1").unwrap();

        let mut ids = vec![
            pinned.id.as_str(),
            defaulted.id.as_str(),
            answer.as_str(),
            allocated.id.as_str(),
            claimed.id.as_str(),
            missing,
        ];
        ids.extend(leaves.iter().map(|(execution, _)| execution.id.as_str()));
        let batch = db.get_execution_driver_slugs_lenient(&ids).unwrap();
        for id in ids.iter().copied() {
            let single = db.get_execution_driver_slug(id).unwrap();
            assert_eq!(
                batch.get(id).cloned().flatten(),
                single,
                "batch and single lookup must agree for {id}"
            );
        }
        // Expected values, asserted directly on both paths as well as parity.
        let expected = [
            (pinned.id.as_str(), Some("copilot")),
            (defaulted.id.as_str(), Some("codex")),
            (allocated.id.as_str(), Some("grok")),
            (claimed.id.as_str(), Some("claude")),
            (leaf_execution.id.as_str(), Some(leaf_driver.as_str())),
            (missing, None),
        ];
        for (id, want) in expected {
            assert_eq!(
                batch.get(id).cloned().flatten().as_deref(),
                want,
                "batch driver for {id}"
            );
            assert_eq!(
                db.get_execution_driver_slug(id).unwrap().as_deref(),
                want,
                "single driver for {id}"
            );
        }
    }
}
