use super::board_runtime_cache::{BoardRuntimeCache, CachedRuntime};
use super::db_diagnostics::StatementCounter;
use super::dispatch_helpers::{RuntimeCacheCost, RuntimePassCost, RuntimePhaseCost, compute_board_task_runtime};
use super::*;
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_INTERACTIVE_CAP, DISPATCH_WAIT_REASON_UNCLASSIFIED,
};
use std::time::Instant;

/// [`collect_task_runtimes`] backed by the engine-wide [`BoardRuntimeCache`].
/// Epochs are read in the same snapshot as the fallback computation, so a hit
/// is exactly the value the uncached path would compute from that snapshot;
/// only misses (changed, expired, never seen, or consulting other items) load
/// execution inputs. Full loads, incremental refreshes and runtime patches
/// all use this collector; callers without a retained cache supply an empty one.
///
/// Task-derived wait annotation runs on hits too, because no epoch versions
/// the task row it reads. It names every card with nothing pending in one
/// set-based pass, so its statements do not grow with the board: a warm pass
/// over a settled board costs the epoch read plus that fixed handful.
///
/// The returned cost splits the pass by phase. Statements are counted as the
/// epoch read, the batched execution inputs plus any specialized per-item
/// classification, and every statement of the annotation.
pub(crate) fn collect_task_runtimes_cached(
    conn: &Connection,
    product_id: &str,
    tasks: &[Task],
    chores: &[Task],
    cache: &BoardRuntimeCache,
    now: i64,
    mut validity: Option<&mut HashMap<String, (bool, Option<i64>)>>,
) -> Result<(Vec<TaskRuntime>, RuntimePassCost)> {
    let started = Instant::now();
    let ids: Vec<&str> = tasks.iter().chain(chores).map(|task| task.id.as_str()).collect();
    let epochs = query_runtime_epochs(conn, &ids)?;
    let items: Vec<(&str, i64)> = ids
        .iter()
        .map(|id| (*id, epochs.get(*id).copied().unwrap_or(0)))
        .collect();
    let lookup = cache.lookup(product_id, &items, now);
    let hits = lookup.hits.iter().filter(|hit| hit.is_some()).count();
    let cache_cost = RuntimeCacheCost {
        hits,
        misses: items.len() - hits,
        statements: 1,
        millis: started.elapsed().as_secs_f64() * 1000.0,
    };

    let mut runtimes = Vec::with_capacity(items.len());
    let mut fresh = Vec::new();
    let mut computed = RuntimePhaseCost {
        cards: cache_cost.misses,
        ..RuntimePhaseCost::default()
    };
    let walked = super::dispatch_helpers::wait_roots_for_board(conn, &ids)?;
    let misses: Vec<_> = items
        .iter()
        .zip(&lookup.hits)
        .filter_map(|((id, _), hit)| hit.is_none().then_some(*id))
        .collect();
    let loading = Instant::now();
    let (inputs, statements) = super::db_diagnostics::count_statements(conn, || {
        super::board_runtime_inputs::load(conn, &misses, &walked, now)
    });
    let mut inputs = inputs?;
    computed.statements += statements;
    computed.millis += loading.elapsed().as_secs_f64() * 1000.0;
    for (((id, epoch), hit), expires_at) in items.iter().zip(lookup.hits).zip(lookup.expiries) {
        let (runtime, cacheable, expires_at) = match hit {
            Some(runtime) => (runtime, true, expires_at),
            None => {
                let miss = Instant::now();
                let result = compute_board_task_runtime(
                    conn,
                    id,
                    &mut computed.statements,
                    now,
                    inputs.remove(*id).expect("every cache miss has runtime inputs"),
                    walked.get(*id),
                )?;
                computed.millis += miss.elapsed().as_secs_f64() * 1000.0;
                if result.cacheable {
                    fresh.push((
                        (*id).to_owned(),
                        CachedRuntime {
                            epoch: *epoch,
                            expires_at: result.expires_at,
                            runtime: result.runtime.clone(),
                        },
                    ));
                }
                (result.runtime, result.cacheable, result.expires_at)
            }
        };
        if let Some(validity) = validity.as_mut() {
            validity.insert((*id).to_owned(), (cacheable, expires_at));
        }
        runtimes.push(runtime);
    }

    // Applied to hits as well as misses: the cache holds the
    // execution-derived runtime, and why a card with no execution is
    // queued comes from its task row, which no epoch versions.
    let annotation = {
        let counter = StatementCounter::install(conn);
        super::queued_wait::annotate_unscheduled_many(
            conn,
            tasks.iter().chain(chores).zip(runtimes.iter_mut()),
            Some(&counter),
        )?
    };
    // The annotation consults global admission state for these outcomes.
    // Retain that dependency in the projection without changing the
    // execution-keyed values stored in the runtime cache.
    if let Some(validity) = validity.as_mut() {
        for runtime in &runtimes {
            if runtime.execution_id.is_none()
                && matches!(
                    runtime.dispatch_wait_reason.as_deref(),
                    Some(DISPATCH_WAIT_REASON_INTERACTIVE_CAP | DISPATCH_WAIT_REASON_UNCLASSIFIED)
                )
                && let Some((cacheable, _)) = validity.get_mut(&runtime.work_item_id)
            {
                *cacheable = false;
            }
        }
    }
    cache.complete(product_id, lookup.pass, fresh);
    let cost = RuntimePassCost {
        statements: cache_cost.statements + computed.statements + annotation.statements(),
        cache: Some(cache_cost),
        computed,
        annotation,
    };
    Ok((runtimes, cost))
}

/// Current `board_runtime_epoch` for every requested card that has one;
/// an item with no row has never had a runtime input written (epoch 0).
fn query_runtime_epochs(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, i64>> {
    let mut stmt = conn.prepare(
        "SELECT work_item_id, epoch FROM board_runtime_epoch
         WHERE work_item_id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = stmt.query_map([serde_json::to_string(ids)?], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    collect_rows(rows).map(|rows| rows.into_iter().collect())
}
