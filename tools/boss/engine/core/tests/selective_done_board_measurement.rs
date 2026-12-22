//! Integration test and reproducible 2,700-done-row board fixture comparing
//! full (`done_sections: None`) vs selective (`done_sections: Some(...)`)
//! `GetWorkTree` payloads over a real isolated engine socket.
//!
//! Fixture recipe (preserved for subsequent app before/after measurements):
//! - 1 product, 3 projects, product-level chores
//! - 20 open/review cards + 5 Merging cards
//! - 2,700 Done cards:
//!   - 15 Today
//!   - 20 Yesterday
//!   - 40 earlier this week (`weekday-2`, `weekday-3`)
//!   - 125 Last Week
//!   - 2,500 Earlier
//! - Realistic ~600-byte descriptions per card + dependencies from open cards
//!   to hidden Earlier prerequisites.
//!
//! Run with `--test_arg=--nocapture --test_output=all` to inspect the measured payload sizes and
//! latencies:
//!   bazel test //tools/boss/engine/core:selective_done_board_measurement_test --test_arg=--nocapture --test_output=all

use std::sync::LazyLock;
use std::time::Instant;

use anyhow::{Result, anyhow};
use boss_client::BossClient;
use boss_protocol::{
    AddDependencyInput, CreateProductInput, CreateProjectInput, DONE_BUCKET_EARLIER, DONE_BUCKET_LAST_WEEK,
    DONE_BUCKET_MERGING, DONE_BUCKET_TODAY, DoneSectionSelection, FrontendEvent, FrontendRequest, WorkItem,
};

mod common;
use common::{TestEngine, TestEngineOptions};

static HARNESS_START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn elapsed_ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

#[derive(Default)]
struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Exact UTF-8 JSON byte length matching `serde_json::to_vec(value)?.len()`
/// without allocating, faulting, or copying multi-megabyte temporary buffers.
fn json_encoded_len(value: &FrontendEvent) -> serde_json::Result<usize> {
    let mut counter = ByteCounter::default();
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

/// Configure a short-lived bulk-seeding connection so multi-megabyte single-tx
/// fixture loads do not spill SQLite's default 2 MiB page cache mid-transaction.
fn open_bulk_seed_connection(path: &std::path::Path) -> Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA synchronous = NORMAL;
         PRAGMA cache_size = -65536;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(conn)
}

struct SeedCheckpointTiming {
    checkpoint_ms: f64,
    busy: i64,
    log: i64,
    checkpointed: i64,
}

fn commit_seed_transaction(tx: rusqlite::Transaction<'_>) -> Result<f64> {
    let t_commit = Instant::now();
    tx.commit()?;
    Ok(elapsed_ms(t_commit))
}

/// Best-effort `PRAGMA wal_checkpoint(PASSIVE)` after the seeding commit.
///
/// PASSIVE copies WAL pages into the database file only when no readers are
/// blocking; otherwise it no-ops (`busy != 0`) and leaves the WAL in place.
/// The fixture does not require a successful checkpoint for correctness —
/// readers can proceed from the WAL — but a completed checkpoint settles
/// the WAL index so measured `GetWorkTree` reads do not pay first-query
/// checkpoint or index work. Time and status are reported separately from
/// commit so fixture-phase evidence can tell a WAL copy from the commit.
fn best_effort_wal_checkpoint(conn: &rusqlite::Connection) -> Result<SeedCheckpointTiming> {
    let t_checkpoint = Instant::now();
    let (busy, log, checkpointed): (i64, i64, i64) = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    Ok(SeedCheckpointTiming {
        checkpoint_ms: elapsed_ms(t_checkpoint),
        busy,
        log,
        checkpointed,
    })
}

/// Reference local-day timestamp: Wednesday 2026-04-08T12:00:00Z (UTC, Sun week start).
const REFERENCE_NOW_EPOCH_SECS: i64 = 1_775_649_600;

/// Same engine, fixture and transport for both navigator request shapes.
/// Each sample starts with a fresh session delta baseline; engine caches retain
/// their normal behavior. Timings include the socket round trip and decoding.
#[tokio::test]
async fn navigator_history_socket_scale_measurement() -> Result<()> {
    let start_offset_ms = elapsed_ms(*HARNESS_START);
    let case_start = Instant::now();
    let t_spawn = Instant::now();
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        ..Default::default()
    })
    .await?;
    let engine_spawn_ms = elapsed_ms(t_spawn);
    let t_rpc_setup = Instant::now();
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let FrontendEvent::WorkItemCreated {
        item: WorkItem::Product(product),
    } = client
        .send_request(&FrontendRequest::CreateProduct {
            input: CreateProductInput::builder()
                .name("Navigator history measurement")
                .build(),
        })
        .await?
    else {
        return Err(anyhow!("expected product"));
    };
    let rpc_setup_ms = elapsed_ms(t_rpc_setup);
    let path = engine.db_path.clone();
    let product_id = product.id.clone();
    let t_seed = Instant::now();
    let (seed_open_ms, seed_insert_ms, seed_commit_ms, seed_checkpoint) =
        tokio::task::spawn_blocking(move || -> Result<_> {
        let t_open = Instant::now();
        let mut conn = open_bulk_seed_connection(&path)?;
        let tx = conn.transaction()?;
        let open_ms = elapsed_ms(t_open);
        let t_insert = Instant::now();
        let description =
            "Synthetic completed work with representative implementation and revision notes. ".repeat(40);
        {
            // Prepare once so SQLite compiles the statement and ~55 task/journal
            // triggers once for the transaction rather than 10,900 times.
            // Supplying `revision_delivered_at` directly for completed revisions
            // writes the exact column value `history_revision_insert_delivered`
            // would backfill (`COALESCE(NEW.completed_at, ...)` = `'1'`) without
            // 5,000 follow-up `UPDATE tasks` row rewrites.
            let mut stmt = tx.prepare(
                "INSERT INTO tasks(id,product_id,kind,name,description,status,parent_task_id,created_at,updated_at,completed_at,revision_delivered_at,autostart)
                 VALUES (?1,?2,?3,?1,?4,?5,?6,'1','1',?7,?8,0)",
            )?;
            for i in 0..10_900 {
                let done = i < 10_000;
                let revision = done && i % 2 == 1;
                let id = format!("navigator-{i:05}");
                let parent_id = revision.then(|| format!("navigator-{:05}", i - 1));
                stmt.execute(rusqlite::params![
                    id,
                    product_id,
                    if revision { "revision" } else { "chore" },
                    description,
                    if done { "done" } else { "todo" },
                    parent_id,
                    done.then_some("1"),
                    revision.then_some("1"),
                ])?;
            }
        }
        let insert_ms = elapsed_ms(t_insert);
        let commit_ms = commit_seed_transaction(tx)?;
        let checkpoint = best_effort_wal_checkpoint(&conn)?;
        Ok((open_ms, insert_ms, commit_ms, checkpoint))
    })
    .await??;
    let fixture_seed_ms = elapsed_ms(t_seed);
    let selection = DoneSectionSelection::for_local_day(REFERENCE_NOW_EPOCH_SECS, 0, 1, [DONE_BUCKET_MERGING.into()]);
    let t_loop = Instant::now();
    let mut measured_work_ms = 0.0;
    let mut encode_len_ms = 0.0;
    let mut connect_ms = 0.0;
    let mut repo_urls_ms = 0.0;
    for sample in 0..3 {
        for bounded in if sample % 2 == 0 { [false, true] } else { [true, false] } {
            let t_conn = Instant::now();
            let mut session = BossClient::connect_socket(engine.socket_str()).await?;
            connect_ms += elapsed_ms(t_conn);
            let start = Instant::now();
            let reply = session
                .send_request(&FrontendRequest::GetWorkTree {
                    product_id: product.id.clone(),
                    delta: true,
                    fetch_seq: Some(sample),
                    done_sections: bounded.then(|| selection.clone()),
                })
                .await?;
            let total_ms = start.elapsed().as_secs_f64() * 1000.0;
            measured_work_ms += total_ms;
            let t_enc = Instant::now();
            let bytes = json_encoded_len(&reply)?;
            encode_len_ms += elapsed_ms(t_enc);
            let FrontendEvent::WorkTreeUpdate { update } = reply else {
                return Err(anyhow!("expected snapshot"));
            };
            assert!(update.base_sequence.is_none());
            let items = ["tasks", "chores"]
                .iter()
                .map(|field| update.changes[field].as_array().unwrap().len())
                .sum::<usize>();
            eprintln!(
                "navigator_socket sample={sample} bounded={bounded} items={items} bytes={bytes} total_ms={total_ms:.3}"
            );
            if !bounded {
                continue;
            }
            assert_eq!(items, 900);
            let start = Instant::now();
            let history = session
                .send_request(&FrontendRequest::GetDoneHistory {
                    query: boss_protocol::DoneHistoryQuery::builder()
                        .product_id(product.id.clone())
                        .build(),
                })
                .await?;
            let history_ms = start.elapsed().as_secs_f64() * 1000.0;
            measured_work_ms += history_ms;
            let t_enc = Instant::now();
            let history_bytes = json_encoded_len(&history)?;
            encode_len_ms += elapsed_ms(t_enc);
            let FrontendEvent::DoneHistoryPage { page } = history else {
                return Err(anyhow!("expected history page"));
            };
            assert_eq!(page.root_ids.len(), boss_protocol::DONE_HISTORY_PAGE_SIZE);
            assert!(page.next_cursor.is_some());
            eprintln!(
                "navigator_page sample={sample} roots={} items={} bytes={history_bytes} total_ms={history_ms:.3}",
                page.root_ids.len(),
                page.items.len()
            );
            let t_urls = Instant::now();
            let _urls = session
                .send_request(&FrontendRequest::GetWorkRepositoryUrls {
                    product_id: product.id.clone(),
                })
                .await?;
            repo_urls_ms += elapsed_ms(t_urls);
            let start = Instant::now();
            let refreshed = session
                .send_request(&FrontendRequest::GetWorkTree {
                    product_id: product.id.clone(),
                    delta: true,
                    fetch_seq: None,
                    done_sections: Some(selection.clone()),
                })
                .await?;
            let refresh_ms = start.elapsed().as_secs_f64() * 1000.0;
            measured_work_ms += refresh_ms;
            let t_enc = Instant::now();
            let refresh_bytes = json_encoded_len(&refreshed)?;
            encode_len_ms += elapsed_ms(t_enc);
            eprintln!(
                "navigator_refresh sample={sample} changed_items=0 bytes={refresh_bytes} total_ms={refresh_ms:.3}"
            );
            let FrontendEvent::WorkTreeUpdate { update: refreshed } = refreshed else {
                return Err(anyhow!("expected delta"));
            };
            assert_eq!(refreshed.base_sequence, Some(update.sequence));
            assert_eq!(refreshed.changes, serde_json::json!({}));
        }
    }
    let loop_total_ms = elapsed_ms(t_loop);
    let harness_overhead_ms = (loop_total_ms - measured_work_ms).max(0.0);
    let t_teardown = Instant::now();
    drop(client);
    engine.shutdown().await;
    let teardown_ms = elapsed_ms(t_teardown);
    let case_total_ms = elapsed_ms(case_start);
    let accounted_ms =
        engine_spawn_ms + rpc_setup_ms + fixture_seed_ms + measured_work_ms + harness_overhead_ms + teardown_ms;
    let unaccounted_ms = (case_total_ms - accounted_ms).max(0.0);
    eprintln!(
        "navigator_phases start_offset_ms={start_offset_ms:.1} engine_spawn_ms={engine_spawn_ms:.1} \
         rpc_setup_ms={rpc_setup_ms:.1} fixture_seed_ms={fixture_seed_ms:.1} \
         (open={seed_open_ms:.1}, insert={seed_insert_ms:.1}, commit={seed_commit_ms:.1}, \
         checkpoint={checkpoint_ms:.1} busy={checkpoint_busy} log={checkpoint_log} \
         checkpointed={checkpointed}) \
         measured_work_ms={measured_work_ms:.1} harness_overhead_ms={harness_overhead_ms:.1} \
         (connect={connect_ms:.1}, encode_len={encode_len_ms:.1}, repo_urls={repo_urls_ms:.1}) \
         teardown_ms={teardown_ms:.1} unaccounted_ms={unaccounted_ms:.1} case_total_ms={case_total_ms:.1}",
        checkpoint_ms = seed_checkpoint.checkpoint_ms,
        checkpoint_busy = seed_checkpoint.busy,
        checkpoint_log = seed_checkpoint.log,
        checkpointed = seed_checkpoint.checkpointed,
    );
    Ok(())
}

#[tokio::test]
async fn measure_full_vs_selective_2700_done_row_board() -> Result<()> {
    let start_offset_ms = elapsed_ms(*HARNESS_START);
    let case_start = Instant::now();
    let t_spawn = Instant::now();
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        ..TestEngineOptions::default()
    })
    .await?;
    let engine_spawn_ms = elapsed_ms(t_spawn);
    let t_rpc_setup = Instant::now();
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;

    let product = match client
        .send_request(&FrontendRequest::CreateProduct {
            input: CreateProductInput::builder()
                .name("Selective Done Measurement")
                .repo_remote_url("git@example.com:boss/selective-done.git")
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated {
            item: WorkItem::Product(p),
        } => p,
        other => return Err(anyhow!("unexpected create_product reply: {other:?}")),
    };

    let mut project_ids = Vec::new();
    for name in ["Core", "App", "Infra"] {
        let project = match client
            .send_request(&FrontendRequest::CreateProject {
                input: CreateProjectInput {
                    product_id: product.id.clone(),
                    name: name.to_owned(),
                    description: None,
                    goal: None,
                    autostart: false,
                    no_design_task: true,
                    design_reasoning_effort_xhigh: false,
                },
            })
            .await?
        {
            FrontendEvent::WorkItemCreated {
                item: WorkItem::Project(p),
            } => p,
            other => return Err(anyhow!("unexpected create_project reply: {other:?}")),
        };
        project_ids.push(project.id);
    }
    let rpc_setup_ms = elapsed_ms(t_rpc_setup);

    // Seed 20 open + 5 merging + 2,700 done rows directly into the isolated
    // test fixture DB in one transaction so seeding stays fast and repeatable.
    let db_path = engine.db_path.clone();
    let product_id = product.id.clone();
    let proj_ids_clone = project_ids.clone();
    let t_seed = Instant::now();
    let (
        open_ids,
        last_week_sample_id,
        earlier_prereq_id,
        seed_open_ms,
        seed_insert_ms,
        seed_commit_ms,
        seed_checkpoint,
    ) = tokio::task::spawn_blocking(move || -> Result<_> {
        let t_open = Instant::now();
        let mut conn = open_bulk_seed_connection(&db_path)?;
        let tx = conn.transaction()?;
        let open_ms = elapsed_ms(t_open);
        let t_insert = Instant::now();
        let body = "Realistic task description with implementation notes, acceptance criteria, and context. ".repeat(7);
        let mut next_short_id = 100i64;
        let mut open_ids = Vec::new();
        let mut last_week_sample_id = String::new();
        let mut earlier_prereq_id = String::new();
        {
            let mut stmt = tx.prepare(
                "INSERT INTO tasks (
                        id, product_id, project_id, kind, name, description, status,
                        created_at, updated_at, autostart, last_status_actor, priority,
                        created_via, short_id, merge_queue_state, completed_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 'human', 'medium', 'manual', ?10, ?11, ?12)",
            )?;
            let mut insert_row = |id: &str,
                                  project_id: Option<&str>,
                                  kind: &str,
                                  status: &str,
                                  merge_queue_state: Option<&str>,
                                  completed_at: Option<&str>,
                                  updated_at: &str|
             -> Result<()> {
                next_short_id += 1;
                stmt.execute(rusqlite::params![
                    id,
                    product_id,
                    project_id,
                    kind,
                    format!("Card {id}"),
                    &body,
                    status,
                    updated_at,
                    updated_at,
                    next_short_id,
                    merge_queue_state,
                    completed_at,
                ])?;
                Ok(())
            };

            for i in 0..20 {
                let id = format!("task_open_{i:04}");
                let pid = proj_ids_clone[i % proj_ids_clone.len()].as_str();
                insert_row(
                    &id,
                    Some(pid),
                    "project_task",
                    "todo",
                    None,
                    None,
                    "2026-04-08T10:00:00Z",
                )?;
                open_ids.push(id);
            }
            for i in 0..5 {
                let id = format!("task_merging_{i:04}");
                let pid = proj_ids_clone[i % proj_ids_clone.len()].as_str();
                insert_row(
                    &id,
                    Some(pid),
                    "project_task",
                    "in_review",
                    Some("queued"),
                    None,
                    "2026-04-08T11:00:00Z",
                )?;
            }

            // 2,700 Done rows across recency buckets:
            // 15 Today, 20 Yesterday, 40 weekday-2/3, 125 Last Week, 2,500 Earlier.
            let buckets: &[(&str, usize, &str)] = &[
                ("today", 15, "2026-04-08T08:00:00Z"),
                ("yesterday", 20, "2026-04-07T15:00:00Z"),
                ("weekday", 40, "2026-04-06T15:00:00Z"),
                ("lastweek", 125, "2026-04-01T15:00:00Z"),
                ("earlier", 2500, "2026-02-15T15:00:00Z"),
            ];
            for &(tag, count, ts) in buckets {
                for i in 0..count {
                    let id = format!("task_done_{tag}_{i:04}");
                    let (pid, kind) = if i % 4 == 0 {
                        (None, "chore")
                    } else {
                        (Some(proj_ids_clone[i % proj_ids_clone.len()].as_str()), "project_task")
                    };
                    insert_row(&id, pid, kind, "done", None, Some(ts), ts)?;
                    if tag == "lastweek" && i == 0 {
                        last_week_sample_id = id.clone();
                    }
                    if tag == "earlier" && i == 0 {
                        earlier_prereq_id = id;
                    }
                }
            }
        }
        let insert_ms = elapsed_ms(t_insert);
        let commit_ms = commit_seed_transaction(tx)?;
        let checkpoint = best_effort_wal_checkpoint(&conn)?;
        Ok((
            open_ids,
            last_week_sample_id,
            earlier_prereq_id,
            open_ms,
            insert_ms,
            commit_ms,
            checkpoint,
        ))
    })
    .await??;

    // Add a dependency from an open task to a hidden Earlier prerequisite.
    client
        .send_request(&FrontendRequest::AddDependency {
            input: AddDependencyInput {
                dependent: open_ids[0].clone(),
                prerequisite: earlier_prereq_id.clone(),
                relation: Some("blocks".into()),
            },
        })
        .await?;
    let fixture_seed_ms = elapsed_ms(t_seed);

    let now_secs = REFERENCE_NOW_EPOCH_SECS;
    let t_queries = Instant::now();
    let mut encode_len_ms = 0.0;

    // 1. Measure legacy full GetWorkTree (`done_sections: None`).
    let t_full = Instant::now();
    let full_reply = client
        .send_request(&FrontendRequest::GetWorkTree {
            product_id: product.id.clone(),
            fetch_seq: Some(1),
            delta: false,
            done_sections: None,
        })
        .await?;
    let full_ms = t_full.elapsed().as_secs_f64() * 1000.0;
    let t_enc = Instant::now();
    let full_bytes = json_encoded_len(&full_reply)?;
    encode_len_ms += elapsed_ms(t_enc);
    let FrontendEvent::WorkTree {
        tasks: full_tasks,
        chores: full_chores,
        ..
    } = full_reply
    else {
        return Err(anyhow!("expected full WorkTree"));
    };
    let full_cards = full_tasks.len() + full_chores.len();
    assert_eq!(full_cards, 2_725);

    // 2. Measure selective GetWorkTree (default expanded: Merging + Today; collapsed: Yesterday, weekday-*, Last Week, Earlier).
    let sel_default =
        DoneSectionSelection::for_local_day(now_secs, 0, 1, [DONE_BUCKET_MERGING.into(), DONE_BUCKET_TODAY.into()]);
    let t_sel = Instant::now();
    let sel_reply = client
        .send_request(&FrontendRequest::GetWorkTree {
            product_id: product.id.clone(),
            fetch_seq: Some(2),
            delta: false,
            done_sections: Some(sel_default.clone()),
        })
        .await?;
    let sel_ms = t_sel.elapsed().as_secs_f64() * 1000.0;
    let t_enc = Instant::now();
    let sel_bytes = json_encoded_len(&sel_reply)?;
    encode_len_ms += elapsed_ms(t_enc);
    let FrontendEvent::WorkTree {
        tasks: sel_tasks,
        chores: sel_chores,
        done_sections,
        dependency_refs,
        ..
    } = sel_reply
    else {
        return Err(anyhow!("expected selective WorkTree"));
    };
    let sel_cards = sel_tasks.len() + sel_chores.len();
    // 20 open + 5 merging + 15 today = 40 cards (instead of 2,725!)
    assert_eq!(sel_cards, 40);
    assert_eq!(dependency_refs.len(), 1);
    assert_eq!(dependency_refs[0].id, earlier_prereq_id);
    assert_eq!(
        done_sections
            .iter()
            .find(|s| s.id == DONE_BUCKET_EARLIER)
            .unwrap()
            .total_count,
        2_500
    );
    assert!(
        sel_bytes * 10 < full_bytes,
        "selective payload ({sel_bytes} B) should be >90% smaller than full ({full_bytes} B)"
    );

    // 3. Establish delta base on selective view, then move a collapsed Last Week row to Earlier.
    let _base = client
        .send_request(&FrontendRequest::GetWorkTree {
            product_id: product.id.clone(),
            fetch_seq: Some(3),
            delta: true,
            done_sections: Some(sel_default.clone()),
        })
        .await?;
    let db_path = engine.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let conn = rusqlite::Connection::open(&db_path)?;
        conn.execute(
            "UPDATE tasks SET completed_at = '2026-01-10T12:00:00Z', updated_at = '2026-01-10T12:00:00Z' WHERE id = ?1",
            [&last_week_sample_id],
        )?;
        Ok(())
    })
    .await??;
    let t_delta = Instant::now();
    let delta_reply = client
        .send_request(&FrontendRequest::GetWorkTree {
            product_id: product.id.clone(),
            fetch_seq: Some(4),
            delta: true,
            done_sections: Some(sel_default),
        })
        .await?;
    let delta_ms = t_delta.elapsed().as_secs_f64() * 1000.0;
    let t_enc = Instant::now();
    let delta_bytes = json_encoded_len(&delta_reply)?;
    encode_len_ms += elapsed_ms(t_enc);
    let FrontendEvent::WorkTreeUpdate { update } = delta_reply else {
        return Err(anyhow!("expected WorkTreeUpdate"));
    };
    assert!(update.changes.get("tasks").is_none());
    assert!(update.changes.get("chores").is_none());
    assert!(update.changes.get("task_runtimes").is_none());

    // 4. Expand Earlier: verify all 2,501 Earlier rows are reachable (no history cap).
    let sel_with_earlier = DoneSectionSelection::for_local_day(
        now_secs,
        0,
        1,
        [
            DONE_BUCKET_MERGING.into(),
            DONE_BUCKET_TODAY.into(),
            DONE_BUCKET_EARLIER.into(),
        ],
    );
    let t_exp = Instant::now();
    let expanded_reply = client
        .send_request(&FrontendRequest::GetWorkTree {
            product_id: product.id.clone(),
            fetch_seq: Some(5),
            delta: false,
            done_sections: Some(sel_with_earlier.clone()),
        })
        .await?;
    let exp_ms = t_exp.elapsed().as_secs_f64() * 1000.0;
    let t_enc = Instant::now();
    let exp_bytes = json_encoded_len(&expanded_reply)?;
    encode_len_ms += elapsed_ms(t_enc);
    let FrontendEvent::WorkTree {
        tasks: exp_tasks,
        chores: exp_chores,
        ..
    } = expanded_reply
    else {
        return Err(anyhow!("expected expanded WorkTree"));
    };
    assert_eq!(exp_tasks.len() + exp_chores.len(), 2_541);

    let reduction_pct = (1.0 - (sel_bytes as f64 / full_bytes as f64)) * 100.0;
    eprintln!(
        "selective_done_board_measurement (2700 done rows): \
         full={{cards={full_cards}, bytes={full_bytes}, ms={full_ms:.1}}} \
         selective={{cards={sel_cards}, bytes={sel_bytes}, ms={sel_ms:.1}, reduction={reduction_pct:.1}%}} \
         collapsed_move_delta={{bytes={delta_bytes}, ms={delta_ms:.1}}} \
         expanded_earlier={{cards=2541, bytes={exp_bytes}, ms={exp_ms:.1}}}"
    );
    // Measure both historical sections expanded, then the complete history.
    let mut expanded = sel_with_earlier;
    expanded.expanded_buckets.insert(DONE_BUCKET_LAST_WEEK.into());
    let mut extra_exp_ms = 0.0;
    for (fetch_seq, label, expected_cards) in [(6, "earlier_and_last_week", 2_665), (7, "all_done", 2_725)] {
        if fetch_seq == 7 {
            expanded
                .expanded_buckets
                .extend(expanded.recency_buckets.iter().map(|bucket| bucket.id.clone()));
        }
        let start = Instant::now();
        let reply = client
            .send_request(&FrontendRequest::GetWorkTree {
                product_id: product.id.clone(),
                fetch_seq: Some(fetch_seq),
                delta: false,
                done_sections: Some(expanded.clone()),
            })
            .await?;
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        extra_exp_ms += elapsed;
        let t_enc = Instant::now();
        let bytes = json_encoded_len(&reply)?;
        encode_len_ms += elapsed_ms(t_enc);
        let FrontendEvent::WorkTree { tasks, chores, .. } = reply else {
            return Err(anyhow!("expected expanded history WorkTree"));
        };
        let cards = tasks.len() + chores.len();
        assert_eq!(cards, expected_cards);
        eprintln!(
            "selective_done_board_measurement expanded_{label}={{cards={cards}, bytes={bytes}, ms={elapsed:.1}}}"
        );
    }
    let queries_total_ms = elapsed_ms(t_queries);
    let measured_work_ms = full_ms + sel_ms + delta_ms + exp_ms + extra_exp_ms;
    let harness_overhead_ms = (queries_total_ms - measured_work_ms).max(0.0);
    let t_teardown = Instant::now();
    drop((
        full_tasks,
        full_chores,
        sel_tasks,
        sel_chores,
        done_sections,
        dependency_refs,
        _base,
        update,
        exp_tasks,
        exp_chores,
        expanded,
        client,
    ));
    engine.shutdown().await;
    let teardown_ms = elapsed_ms(t_teardown);
    let case_total_ms = elapsed_ms(case_start);
    let accounted_ms =
        engine_spawn_ms + rpc_setup_ms + fixture_seed_ms + measured_work_ms + harness_overhead_ms + teardown_ms;
    let unaccounted_ms = (case_total_ms - accounted_ms).max(0.0);
    eprintln!(
        "selective_done_board_phases start_offset_ms={start_offset_ms:.1} engine_spawn_ms={engine_spawn_ms:.1} \
         rpc_setup_ms={rpc_setup_ms:.1} fixture_seed_ms={fixture_seed_ms:.1} \
         (open={seed_open_ms:.1}, insert={seed_insert_ms:.1}, commit={seed_commit_ms:.1}, \
         checkpoint={checkpoint_ms:.1} busy={checkpoint_busy} log={checkpoint_log} \
         checkpointed={checkpointed}) \
         measured_work_ms={measured_work_ms:.1} harness_overhead_ms={harness_overhead_ms:.1} \
         (encode_len={encode_len_ms:.1}) teardown_ms={teardown_ms:.1} \
         unaccounted_ms={unaccounted_ms:.1} case_total_ms={case_total_ms:.1}",
        checkpoint_ms = seed_checkpoint.checkpoint_ms,
        checkpoint_busy = seed_checkpoint.busy,
        checkpoint_log = seed_checkpoint.log,
        checkpointed = seed_checkpoint.checkpointed,
    );
    Ok(())
}
