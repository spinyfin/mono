//! Board refresh cost and refresh reason for each kind of engine write, on the
//! production-shaped fixture. The write mix is synthetic: mostly run state
//! changes, with the bookkeeping writes that accompany them.
use super::wait_scale_fixture::{PRODUCT, open_seeded};
use super::*;
use crate::board_caches::BoardCaches;
use crate::board_projection::{CachedProjection, Refresh};
use crate::db_diagnostics::read_volume::{Measured, measure};
use boss_metrics::population_timing::PopulationTrace;
use boss_protocol::{DoneRecencyBucketBoundary, DoneSectionSelection};
use std::collections::BTreeMap;

const NOW: i64 = 1900000000;
/// Revisions per root on the long-family board.
const FAMILY: usize = 11;

fn selection() -> DoneSectionSelection {
    DoneSectionSelection {
        expanded_buckets: Default::default(),
        visible_revision_roots: false,
        recency_buckets: vec![DoneRecencyBucketBoundary {
            id: "earlier".into(),
            start_epoch_secs: None,
            end_epoch_secs: None,
        }],
    }
}

/// One write per board notification, labelled by what the engine was doing.
fn write_mix() -> Vec<(&'static str, String)> {
    let mut writes = Vec::new();
    // Running chores: 6465..6505 with `g % 8 < 3`.
    let running: Vec<usize> = (6465..6505).filter(|n| (n - 6465) % 8 < 3).collect();
    for step in 0..100 {
        let n = running[step % running.len()];
        let status = if (step / running.len()).is_multiple_of(2) {
            "waiting_human"
        } else {
            "running"
        };
        writes.push((
            "run state",
            format!("UPDATE work_executions SET status = '{status}' WHERE id = 'exec_ws{n:05}_i'"),
        ));
    }
    for step in 0..20 {
        let n = 3760 + step * 4;
        writes.push((
            "task status",
            format!("UPDATE tasks SET status = 'active' WHERE id = 'task_ws{n:05}'"),
        ));
    }
    for step in 0..6 {
        let n = 6505 + step;
        writes.push((
            "attention item",
            format!(
                "INSERT INTO work_attention_items(id, work_item_id, kind, status, title, body_markdown, created_at)
             VALUES ('attn_mix{step}', 'task_ws{n:05}', 'pr_review_cycle_bound', 'open', 'Mix', 'Mix', '1800000000')"
            ),
        ));
        writes.push((
            "attention item",
            format!(
                "UPDATE work_attention_items SET status = 'resolved', resolved_at = '1800000001' WHERE id = 'attn_mix{step}'"
            ),
        ));
    }
    for step in 0..12 {
        let n = [4101, 4121, 4141, 4161, 4181, 6506][step % 6];
        let status = if step < 6 { "supervising" } else { "completed" };
        writes.push((
            "review batch",
            format!("UPDATE pr_review_batches SET status = '{status}' WHERE id = 'batch_ws{n:05}'"),
        ));
    }
    for step in 0..6 {
        let (dependent, prerequisite) = (6325 + step, 6340 + step);
        writes.push((
            "dependency",
            format!(
                "INSERT INTO work_item_dependencies(dependent_id, prerequisite_id, relation, created_at)
             VALUES ('task_ws{dependent:05}', 'task_ws{prerequisite:05}', 'blocks', '1800000000')"
            ),
        ));
    }
    for step in 0..4 {
        writes.push((
            "project",
            format!("UPDATE projects SET goal = 'Mix {step}', updated_at = '1800000000' WHERE id = 'proj_ws{step:03}'"),
        ));
    }
    for step in 0..4 {
        let n = 3772 + step * 4;
        writes.push((
            "attention group",
            format!(
                "INSERT INTO attention_groups(id, product_id, kind, association_task_id, source_kind, source_task_id,
                                          grouping_key, generation, state, created_at)
             VALUES ('atg_mix{step}', '{PRODUCT}', 'question', 'task_ws{n:05}', 'task_transcript', 'task_ws{n:05}',
                     'mix-{step}', 1, 'open', '1800000000')"
            ),
        ));
    }
    writes.push((
        "idea",
        format!(
            "INSERT INTO ideas(id, short_id, product_id, name, body, status, created_via, created_at, updated_at)
         VALUES ('idea_mix', 9001, '{PRODUCT}', 'Mix', '', 'draft', 'cli', '1800000000', '1800000000')"
        ),
    ));
    writes.push((
        "product timestamp",
        format!("UPDATE products SET updated_at = '1800000000' WHERE id = '{PRODUCT}'"),
    ));
    writes
}

/// Roots in review whose next review run is queued, each with a long revision
/// history. Their wait depends on other items, so every refresh checks them.
fn add_long_families(db: &WorkDb) {
    let conn = db.connect().unwrap();
    for root in (4102..4198).step_by(4) {
        conn.execute(
            "INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at)
             VALUES (?1, ?2, 'pr_review', 'ready', 'https://example.invalid/wait-scale', '1800000000')",
            params![format!("exec_long{root}"), format!("task_ws{root:05}")],
        )
        .unwrap();
        for index in 0..FAMILY {
            conn.execute(
                "INSERT INTO tasks(id, product_id, project_id, kind, name, description, status, created_at, updated_at,
                                   autostart, short_id, parent_task_id, completed_at)
                 SELECT ?1, product_id, project_id, 'revision', 'Long family', description, 'done', created_at,
                        updated_at, 1, ?2, id, '1790000000' FROM tasks WHERE id = ?3",
                params![
                    format!("task_long{root}_{index:02}"),
                    (20_000 + root * 100 + index) as i64,
                    format!("task_ws{root:05}")
                ],
            )
            .unwrap();
        }
    }
}

/// Pages and milliseconds held, one entry per refresh.
#[derive(Default)]
struct Tally(Vec<(u64, f64)>);

impl Tally {
    fn add(&mut self, reads: &Measured) {
        self.0.push((reads.pages, reads.held.as_secs_f64() * 1000.0));
    }

    fn print(&self, label: &str) {
        let refreshes = self.0.len();
        let pages: u64 = self.0.iter().map(|(pages, _)| pages).sum();
        let max_pages = self.0.iter().map(|(pages, _)| *pages).max().unwrap_or_default();
        let held: f64 = self.0.iter().map(|(_, held)| held).sum();
        let max_held = self.0.iter().map(|(_, held)| *held).fold(0.0, f64::max);
        println!(
            "{label:<44} refreshes={refreshes:<4} pages avg={:<7} max={max_pages:<7} held_ms avg={:<8.2} max={max_held:<8.2}",
            pages / refreshes as u64,
            held / refreshes as f64,
        );
    }
}

fn refresh(db: &WorkDb, model: &mut Option<CachedProjection>, caches: &BoardCaches) -> (WorkTree, Refresh) {
    db.refresh_board_projection_for_selection(
        PRODUCT,
        model,
        &mut PopulationTrace::disabled(),
        caches,
        NOW,
        Some(&selection()),
    )
    .unwrap()
}

/// Both sides of the comparison run on one host, one after the other.
fn compare_mix(board: &str, long_families: bool) {
    for scoped in [false, true] {
        measure_mix(board, long_families, scoped);
    }
}

fn measure_mix(board: &str, long_families: bool, scoped: bool) {
    let (_dir, db) = open_seeded("board-refresh-mix");
    if long_families {
        add_long_families(&db);
    }
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(&format!("BEGIN; {} COMMIT;", super::wait_scale_payload::PAYLOAD_SQL))
            .unwrap();
        // Retained run observations add overflow pages at realistic file scale.
        // Keep the same row counts with a 100 KB observation per run.
        conn.execute_batch("UPDATE work_runs SET tmux_pane_observation = printf('%.100000c', 'x'); ANALYZE;")
            .unwrap();
        let page_size: u64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0)).unwrap();
        let page_count: u64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0)).unwrap();
        let file_bytes = std::fs::metadata(db.path()).unwrap().len();
        println!(
            "board={board} scoped={scoped} page_size={page_size} page_count={page_count} file_bytes={file_bytes} allocated_bytes={}",
            page_size * page_count
        );
    }
    db.set_metadata(
        crate::flags::SCOPED_BOARD_REFRESH.name,
        if scoped { "true" } else { "false" },
    )
    .unwrap();
    let caches = BoardCaches::default();
    let mut model = None;
    refresh(&db, &mut model, &caches);
    let mut by_write: BTreeMap<String, Tally> = BTreeMap::new();
    let mut by_reason: BTreeMap<String, u64> = BTreeMap::new();
    for (label, sql) in write_mix() {
        assert_eq!(db.connect().unwrap().execute(&sql, []).unwrap(), 1, "{sql}");
        let ((_, outcome), reads) = measure(|| refresh(&db, &mut model, &caches));
        let outcome = match outcome {
            Refresh::Incremental(_) => "incremental".to_owned(),
            Refresh::Snapshot(reason) => format!("full:{reason}"),
        };
        for key in [format!("{label} / {outcome}"), "~ all writes".to_owned()] {
            by_write.entry(key).or_default().add(&reads);
        }
        *by_reason.entry(outcome).or_default() += 1;
    }
    println!("board={board} scoped={scoped} refreshes by reason: {by_reason:?}");
    for (label, tally) in &by_write {
        tally.print(label);
    }
    let (actual, _) = refresh(&db, &mut model, &caches);
    let (expected, _) = refresh(&db, &mut None, &caches);
    assert_eq!(
        serde_json::to_value(&actual).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
}

#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn board_refresh_mix_scale_fixture_board() {
    compare_mix("fixture", false);
}

#[test]
#[ignore = "production-cardinality scale measurement; run by //tools/boss/engine/work-db:work_db_scale_test"]
fn board_refresh_mix_scale_long_families() {
    compare_mix("long-families", true);
}
