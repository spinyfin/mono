//! A write reads only the cards it affects, and the board that results is the
//! one a complete rebuild gives.
use super::board_projection_tests::check;
use super::*;
use crate::board_caches::BoardCaches;
use crate::board_projection::{CachedProjection, Refresh};
use boss_metrics::population_timing::PopulationTrace;
use boss_protocol::{DoneRecencyBucketBoundary, DoneSectionSelection};

const NOW: i64 = 100;

fn board(label: &str) -> (WorkDb, String) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path(label)).unwrap();
    let product = make_revision_product(&db, label);
    (db, product)
}

fn project(db: &WorkDb, product: &str, name: &str) -> String {
    db.create_project(CreateProjectInput {
        product_id: product.to_owned(),
        name: name.to_owned(),
        description: None,
        goal: None,
        autostart: true,
        no_design_task: true,
        design_reasoning_effort_xhigh: false,
    })
    .unwrap()
    .id
}

fn project_task(db: &WorkDb, product: &str, project: &str, name: &str) -> String {
    db.create_task(
        CreateTaskInput::builder()
            .product_id(product)
            .project_id(project)
            .name(name)
            .autostart(false)
            .build(),
    )
    .unwrap()
    .id
}

fn run(db: &WorkDb, item: &str, status: ExecutionStatus) -> String {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(item)
            .kind(ExecutionKind::ChoreImplementation)
            .status(status)
            .build(),
    )
    .unwrap()
    .id
}

fn write(db: &WorkDb, sql: &str) {
    db.connect()
        .unwrap()
        .execute(sql, [])
        .unwrap_or_else(|e| panic!("{e}: {sql}"));
}

fn block(db: &WorkDb, dependent: &str, prerequisite: &str) {
    write(
        db,
        &format!(
            "INSERT OR IGNORE INTO work_item_dependencies(dependent_id, prerequisite_id, relation, created_at)
             VALUES ('{dependent}', '{prerequisite}', 'blocks', '1')"
        ),
    );
}

fn cards_read(refresh: Refresh, context: &str) -> usize {
    match refresh {
        Refresh::Incremental(cards) => cards,
        Refresh::Snapshot(reason) => panic!("complete rebuild ({reason}) after {context}"),
    }
}

fn folded() -> DoneSectionSelection {
    DoneSectionSelection {
        expanded_buckets: Default::default(),
        visible_revision_roots: true,
        recency_buckets: vec![DoneRecencyBucketBoundary {
            id: "earlier".into(),
            start_epoch_secs: None,
            end_epoch_secs: None,
        }],
    }
}

/// Same comparison as [`check`], for a board with its done sections folded.
fn check_folded(db: &WorkDb, product: &str, model: &mut Option<CachedProjection>, context: &str) -> Refresh {
    let selection = folded();
    let read = |model: &mut Option<CachedProjection>| {
        db.refresh_board_projection_for_selection(
            product,
            model,
            &mut PopulationTrace::disabled(),
            &BoardCaches::default(),
            NOW,
            Some(&selection),
        )
        .unwrap()
    };
    let (actual, refresh) = read(model);
    let (expected, _) = read(&mut None);
    let (actual, expected) = (
        serde_json::to_value(&actual).unwrap(),
        serde_json::to_value(&expected).unwrap(),
    );
    for (part, expected) in expected.as_object().unwrap() {
        assert_eq!(actual.get(part), Some(expected), "{part} after {context}");
    }
    assert_eq!(actual, expected, "after {context}");
    let model = model.as_ref().unwrap();
    let encoded = model.encoded_bytes();
    assert!(
        (encoded..=encoded + 6).contains(&model.retained_bytes),
        "after {context}"
    );
    refresh
}

#[test]
fn a_project_change_reads_that_projects_cards() {
    let (db, product) = board("scope-project");
    let (first, second) = (project(&db, &product, "first"), project(&db, &product, "second"));
    let moving = project_task(&db, &product, &first, "moving");
    for name in ["a", "b"] {
        run(&db, &project_task(&db, &product, &first, name), ExecutionStatus::Ready);
    }
    for index in 0..20 {
        project_task(&db, &product, &second, &format!("other {index}"));
    }
    let (mut model, mut folded_model) = (None, None);
    check(&db, &product, &mut model, NOW);
    check_folded(&db, &product, &mut folded_model, "cold read");
    for (sql, cards) in [
        (format!("UPDATE projects SET name = 'renamed' WHERE id = '{first}'"), 3),
        (
            format!(
                "UPDATE projects SET parked_at = '1', parked_by = 'human', parked_reason = 'hold', \
                 parked_via = 'direct' WHERE id = '{first}'"
            ),
            3,
        ),
        // Leaving the parked project changes the moved card alone.
        (
            format!("UPDATE tasks SET project_id = '{second}' WHERE id = '{moving}'"),
            1,
        ),
        (
            format!(
                "UPDATE projects SET parked_at = NULL, parked_by = NULL, parked_reason = NULL, \
                 parked_via = NULL WHERE id = '{first}'"
            ),
            2,
        ),
        (
            format!("UPDATE tasks SET project_id = NULL, kind = 'chore' WHERE id = '{moving}'"),
            1,
        ),
        (
            format!("UPDATE projects SET status = 'archived' WHERE id = '{first}'"),
            2,
        ),
        (
            format!("UPDATE tasks SET deleted_at = '2' WHERE project_id = '{first}'"),
            0,
        ),
    ] {
        write(&db, &sql);
        assert_eq!(
            check(&db, &product, &mut model, NOW),
            Refresh::Incremental(cards),
            "{sql}"
        );
        cards_read(check_folded(&db, &product, &mut folded_model, &sql), &sql);
    }
}

#[test]
fn a_dependency_change_reaches_every_card_waiting_behind_it() {
    let (db, product) = board("scope-dependency");
    let other = make_revision_product(&db, "scope-upstream");
    let card = |product: &str, name: &str| create_test_chore_manual(&db, product, name).id;
    let (near, far, unrelated) = (
        card(&product, "near"),
        card(&product, "far"),
        card(&product, "unrelated"),
    );
    let (upstream, source) = (card(&other, "upstream"), card(&other, "source"));
    for item in [&near, &far, &upstream] {
        run(&db, item, ExecutionStatus::WaitingDependency);
    }
    run(&db, &unrelated, ExecutionStatus::Running);
    let mut model = None;
    check(&db, &product, &mut model, NOW);
    let mut step = |change: &dyn Fn(), context: &str| {
        change();
        cards_read(check(&db, &product, &mut model, NOW), context)
    };
    assert_eq!(step(&|| block(&db, &far, &near), "far waits for near"), 2);
    assert_eq!(step(&|| block(&db, &near, &upstream), "near waits for upstream"), 2);
    // Neither end of this edge is on the board, but it is the root of both waits.
    assert_eq!(step(&|| block(&db, &upstream, &source), "upstream waits for source"), 2);
    for status in ["active", "blocked", "done"] {
        let sql = format!("UPDATE tasks SET status = '{status}' WHERE id = '{source}'");
        assert_eq!(step(&|| write(&db, &sql), &sql), 2);
    }
    let sql = format!("DELETE FROM work_item_dependencies WHERE dependent_id = '{near}'");
    assert_eq!(step(&|| write(&db, &sql), &sql), 2);
    let sql = format!("UPDATE tasks SET name = 'renamed' WHERE id = '{unrelated}'");
    assert_eq!(step(&|| write(&db, &sql), &sql), 1);
}

#[test]
fn lists_beside_the_cards_are_replaced_without_a_rebuild() {
    let (db, product) = board("scope-lists");
    let parent = project(&db, &product, "parent");
    let card = project_task(&db, &product, &parent, "card");
    let execution = run(&db, &card, ExecutionStatus::Running);
    for index in 0..20 {
        create_test_chore_manual(&db, product.clone(), format!("other {index}"));
    }
    let (mut model, mut folded_model) = (None, None);
    check(&db, &product, &mut model, NOW);
    check_folded(&db, &product, &mut folded_model, "cold read");
    for sql in [
        format!(
            "INSERT INTO work_attention_items(id, work_item_id, kind, status, title, body_markdown, created_at)
             VALUES ('notice', '{card}', 'deferred_scope_candidate_notice', 'open', 'a', 'b', '1')"
        ),
        format!("UPDATE tasks SET deleted_at = '1' WHERE id = '{card}'"),
        format!("UPDATE tasks SET deleted_at = NULL WHERE id = '{card}'"),
        "UPDATE work_attention_items SET status = 'resolved' WHERE id = 'notice'".to_owned(),
        format!(
            "INSERT INTO work_attention_items(id, execution_id, kind, status, title, body_markdown, created_at)
             VALUES ('run-item', '{execution}', 'test', 'open', 'a', 'b', '1')"
        ),
        format!(
            "INSERT INTO work_attention_items(id, work_item_id, kind, status, title, body_markdown, created_at)
             VALUES ('banner', '{product}', 'test', 'open', 'a', 'b', '1')"
        ),
        "DELETE FROM work_attention_items WHERE id = 'banner'".to_owned(),
        format!(
            "INSERT INTO attention_groups(id, product_id, kind, association_task_id, source_kind, source_task_id,
                                          grouping_key, generation, state, created_at)
             VALUES ('group', '{product}', 'question', '{card}', 'task_transcript', '{card}', 'key', 1, 'open', '1')"
        ),
        "INSERT INTO attentions(id, group_id, ordinal, created_at) VALUES ('member', 'group', 1, '1')".to_owned(),
        "UPDATE attentions SET answer_state = 'answered', answer = 'yes' WHERE id = 'member'".to_owned(),
        "UPDATE attention_groups SET state = 'dismissed', dismissed_at = '2' WHERE id = 'group'".to_owned(),
        format!(
            "INSERT INTO ideas(id, short_id, product_id, name, created_at, updated_at)
             VALUES ('idea', 9001, '{product}', 'idea', '1', '1')"
        ),
        "UPDATE ideas SET name = 'better idea' WHERE id = 'idea'".to_owned(),
        "DELETE FROM ideas WHERE id = 'idea'".to_owned(),
        format!(
            "INSERT INTO planner_runs(id, project_id, product_id, caller, outcome, created_at, updated_at)
             VALUES ('plan', '{parent}', '{product}', 'test', 'running', '1', '1')"
        ),
        "UPDATE planner_runs SET outcome = 'failed', updated_at = '2' WHERE id = 'plan'".to_owned(),
    ] {
        write(&db, &sql);
        let cards = cards_read(check(&db, &product, &mut model, NOW), &sql);
        assert!(cards <= 1, "{cards} cards read after {sql}");
        cards_read(check_folded(&db, &product, &mut folded_model, &sql), &sql);
    }
    assert_eq!(model.unwrap().tree().planner_runs.len(), 1);
}

/// Waiting cards are checked on every refresh. Their finished revisions must
/// not use up the refresh's card limit, nor be read again for no change.
#[test]
fn waiting_cards_with_long_histories_do_not_force_a_rebuild() {
    let (db, product) = board("scope-waiting");
    let worker = create_test_chore_manual(&db, product.clone(), "worker").id;
    let execution = run(&db, &worker, ExecutionStatus::Running);
    let roots = 8;
    for index in 0..roots {
        let root = create_test_chore_manual(&db, product.clone(), format!("root {index}")).id;
        write(
            &db,
            &format!(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/a/b/pull/{index}' WHERE id = '{root}'"
            ),
        );
        db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
        for _ in 0..boss_board_projection::MAX_AFFECTED / roots {
            insert_revision_row(&db, &product, &root);
        }
    }
    write(
        &db,
        "UPDATE tasks SET status = 'done', completed_at = '1' WHERE kind = 'revision'",
    );
    let mut model = None;
    check(&db, &product, &mut model, NOW);
    let finish = |status: &str| {
        write(
            &db,
            &format!("UPDATE work_executions SET status = '{status}' WHERE id = '{execution}'"),
        )
    };
    finish("waiting_human");
    assert_eq!(check(&db, &product, &mut model, NOW), Refresh::Incremental(1));
    db.set_metadata(crate::flags::SCOPED_BOARD_REFRESH.name, "false")
        .unwrap();
    finish("running");
    assert_eq!(
        check(&db, &product, &mut model, NOW),
        Refresh::Snapshot("affected_limit")
    );
}

#[test]
fn turning_scoped_refresh_off_restores_the_rebuild_for_board_wide_tables() {
    let (db, product) = board("scope-off");
    let parent = project(&db, &product, "parent");
    let card = project_task(&db, &product, &parent, "card");
    let mut model = None;
    check(&db, &product, &mut model, NOW);
    let mut rename = |table: &str, id: &str, name: &str| {
        write(&db, &format!("UPDATE {table} SET name = '{name}' WHERE id = '{id}'"));
        check(&db, &product, &mut model, NOW)
    };
    let set = |value: &str| db.set_metadata(crate::flags::SCOPED_BOARD_REFRESH.name, value).unwrap();
    assert_eq!(rename("projects", &parent, "one"), Refresh::Incremental(1));
    set("false");
    assert_eq!(rename("projects", &parent, "two"), Refresh::Snapshot("broad_input"));
    assert_eq!(rename("tasks", &card, "two"), Refresh::Incremental(1));
    set("true");
    assert_eq!(rename("projects", &parent, "three"), Refresh::Incremental(1));
}

#[test]
fn upgrading_replaces_the_triggers_that_named_no_item() {
    let (db, product) = board("scope-upgrade");
    let parent = project(&db, &product, "parent");
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "DROP TRIGGER board_changes_projects_UPDATE;
         CREATE TRIGGER board_changes_projects_UPDATE AFTER UPDATE ON projects
         BEGIN INSERT INTO board_changes(source) VALUES ('projects'); END;",
    )
    .unwrap();
    let journalled = |name: &str| -> Vec<Option<String>> {
        conn.execute("DELETE FROM board_changes", []).unwrap();
        conn.execute("UPDATE projects SET name = ?2 WHERE id = ?1", params![parent, name])
            .unwrap();
        let mut stmt = conn.prepare("SELECT item_id FROM board_changes").unwrap();
        collect_rows(stmt.query_map([], |row| row.get(0)).unwrap()).unwrap()
    };
    assert_eq!(journalled("before"), [None]);
    crate::board_journal_scope::migrate(&conn).unwrap();
    assert_eq!(journalled("after"), [Some(parent.clone())]);
    drop(conn);
    // Rewriting a setting with the value it already has is not a change.
    let mut model = None;
    db.set_metadata("dispatch_paused", "0").unwrap();
    check(&db, &product, &mut model, NOW);
    db.set_metadata("dispatch_paused", "0").unwrap();
    assert_eq!(check(&db, &product, &mut model, NOW), Refresh::Incremental(0));
    db.set_metadata("dispatch_paused", "1").unwrap();
    assert_eq!(check(&db, &product, &mut model, NOW), Refresh::Snapshot("broad_input"));
}

/// Small deterministic generator, so a failing step can be replayed.
struct Steps(u64);

impl Steps {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % limit
    }

    fn pick<'a>(&mut self, from: &'a [String]) -> &'a str {
        &from[self.below(from.len())]
    }

    fn word(&mut self, from: &[&'static str]) -> &'static str {
        from[self.below(from.len())]
    }
}

/// Long mixed histories: every step is one write, and after every step the
/// retained board equals a complete rebuild without having needed one.
#[test]
fn mixed_histories_match_a_complete_rebuild_at_every_step() {
    for seed in 1..=4 {
        mixed_history(seed);
    }
}

fn mixed_history(seed: u64) {
    let (db, product) = board("scope-mixed");
    let other = make_revision_product(&db, "scope-mixed-other");
    let projects = [project(&db, &product, "first"), project(&db, &product, "second")];
    let mut cards = Vec::new();
    for index in 0..12 {
        cards.push(match index % 3 {
            0 => create_test_chore_manual(&db, product.clone(), format!("chore {index}")).id,
            slot => project_task(&db, &product, &projects[slot - 1], &format!("task {index}")),
        });
    }
    for index in 0..3 {
        cards.push(create_test_chore_manual(&db, other.clone(), format!("other {index}")).id);
    }
    let roots = cards.clone();
    for index in 0..6 {
        cards.push(insert_revision_row(&db, &product, &roots[index * 2 % 12]));
    }
    let executions: Vec<String> = cards
        .iter()
        .step_by(2)
        .map(|card| run(&db, card, ExecutionStatus::Ready))
        .collect();
    let (mut model, mut folded_model) = (None, None);
    check(&db, &product, &mut model, NOW);
    check_folded(&db, &product, &mut folded_model, "cold read");
    let mut steps = Steps(seed);
    for step in 0..90 {
        let card = steps.pick(&cards).to_owned();
        let sql = match steps.below(15) {
            0..=2 => {
                let status = steps.word(&["todo", "active", "blocked", "in_review", "done", "archived"]);
                let completed = if status == "done" { "'1'" } else { "NULL" };
                format!("UPDATE tasks SET status = '{status}', completed_at = {completed} WHERE id = '{card}'")
            }
            3 | 4 => {
                let status = steps.word(&["ready", "waiting_dependency", "running", "waiting_human", "completed"]);
                let execution = steps.pick(&executions);
                format!("UPDATE work_executions SET status = '{status}' WHERE id = '{execution}'")
            }
            5 | 6 => {
                // Edges point one way, so waits never form a cycle.
                let (a, b) = (steps.below(roots.len()), steps.below(roots.len()));
                let (dependent, prerequisite) = (&roots[a.max(b)], &roots[a.min(b)]);
                if a == b {
                    format!("DELETE FROM work_item_dependencies WHERE dependent_id = '{dependent}'")
                } else {
                    format!(
                        "INSERT OR IGNORE INTO work_item_dependencies(dependent_id, prerequisite_id, relation, created_at)
                         VALUES ('{dependent}', '{prerequisite}', 'blocks', '1')"
                    )
                }
            }
            7 => {
                let (table, id) = if steps.below(2) == 0 {
                    ("projects", steps.pick(&projects).to_owned())
                } else {
                    ("tasks", card)
                };
                if steps.below(2) == 0 {
                    format!(
                        "UPDATE {table} SET parked_at = '1', parked_by = 'human', parked_reason = 'hold',
                                            parked_via = 'direct' WHERE id = '{id}'"
                    )
                } else {
                    format!(
                        "UPDATE {table} SET parked_at = NULL, parked_by = NULL, parked_reason = NULL,
                                            parked_via = NULL WHERE id = '{id}'"
                    )
                }
            }
            8 => {
                let project = steps.pick(&projects);
                format!(
                    "UPDATE tasks SET project_id = '{project}', kind = 'project_task', ordinal = {step}
                     WHERE id = '{card}' AND kind != 'revision'"
                )
            }
            9 => format!(
                "UPDATE tasks SET project_id = NULL, kind = 'chore', ordinal = NULL
                 WHERE id = '{card}' AND kind != 'revision'"
            ),
            10 => {
                let deleted = steps.word(&["'1'", "NULL", "NULL"]);
                format!("UPDATE tasks SET deleted_at = {deleted} WHERE id = '{card}'")
            }
            11 => {
                let root = steps.pick(&roots[..12]);
                format!("UPDATE tasks SET parent_task_id = '{root}' WHERE id = '{card}' AND kind = 'revision'")
            }
            12 => {
                let project = steps.pick(&projects);
                let status = steps.word(&["planned", "active", "done"]);
                format!("UPDATE projects SET name = 'project {step}', status = '{status}' WHERE id = '{project}'")
            }
            13 => format!(
                "INSERT INTO work_attention_items(id, work_item_id, kind, status, title, body_markdown, created_at)
                 VALUES ('item-{step}', '{card}', 'worker_recovery_exhausted', 'open', 'a', 'b', '{step}')"
            ),
            _ => format!(
                "INSERT INTO pr_review_batches(id, cycle_root_id, base_sha, classification_json, created_at, phase,
                                               pr_number, pr_url, status, target_sha, updated_at)
                 VALUES ('batch-{step}', '{}', 'base', '{{}}', '1', 'pre_merge', 7,
                         'https://github.com/a/b/pull/7', '{}', 'head-{step}', '1')",
                steps.pick(&roots),
                steps.word(&["collecting", "completed"]),
            ),
        };
        let context = format!("seed {seed} step {step}: {sql}");
        write(&db, &sql);
        println!("{context}");
        cards_read(check(&db, &product, &mut model, NOW), &context);
        cards_read(check_folded(&db, &product, &mut folded_model, &context), &context);
    }
}

#[test]
fn queued_without_executions_tracks_interactive_cap_in_both_modes() {
    use boss_engine_storage_values::dispatch_wait::{
        DISPATCH_WAIT_REASON_INTERACTIVE_CAP, DISPATCH_WAIT_REASON_UNCLASSIFIED,
    };
    for scoped in [false, true] {
        let (db, product) = board("scope-interactive-cap");
        db.set_metadata(crate::flags::SCOPED_BOARD_REFRESH.name, &scoped.to_string())
            .unwrap();
        db.set_metadata("dispatch_concurrency_limit", "1").unwrap();
        let queued = create_test_chore(&db, &product, "queued without execution").id;
        let root = make_in_review_chore(&db, &product, "https://github.com/example/repo/pull/42");
        let revision = insert_revision_row(&db, &product, &root);
        write(&db, &format!("UPDATE tasks SET autostart = 1 WHERE id = '{revision}'"));
        let occupant = create_test_chore(&db, &product, "occupant").id;
        let execution = run(&db, &occupant, ExecutionStatus::Running);
        let mut model = None;
        for (status, reason) in [
            ("running", DISPATCH_WAIT_REASON_INTERACTIVE_CAP),
            ("completed", DISPATCH_WAIT_REASON_UNCLASSIFIED),
            ("running", DISPATCH_WAIT_REASON_INTERACTIVE_CAP),
        ] {
            write(
                &db,
                &format!("UPDATE work_executions SET status = '{status}' WHERE id = '{execution}'"),
            );
            check(&db, &product, &mut model, NOW);
            for id in [&queued, &revision] {
                let runtime = model
                    .as_ref()
                    .unwrap()
                    .tree()
                    .task_runtimes
                    .iter()
                    .find(|r| &r.work_item_id == id)
                    .unwrap();
                assert!(runtime.execution_id.is_none());
                assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some(reason));
            }
        }
        // A large overflow backlog is reclassified as a set. Unchanged waits
        // do not consume the scoped read limit; the rollback path counts them.
        for index in 0..260 {
            create_test_chore(&db, &product, format!("overflow {index}"));
        }
        check(&db, &product, &mut model, NOW);
        write(
            &db,
            &format!("UPDATE tasks SET name = 'renamed occupant' WHERE id = '{occupant}'"),
        );
        let outcome = check(&db, &product, &mut model, NOW);
        assert_eq!(
            outcome,
            if scoped {
                Refresh::Incremental(1)
            } else {
                Refresh::Snapshot("affected_limit")
            }
        );
    }
}

#[test]
fn plan_correction_and_focus_changes_refresh_wait_captions() {
    use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_FOCUS_MODE;
    use boss_protocol::DispatchFocus;

    let (db, product) = board("scope-metadata-captions");
    let alpha = project(&db, &product, "Alpha");
    let beta = project(&db, &product, "Beta");

    // A task held by a project plan correction row.
    let held = project_task(&db, &product, &alpha, "held task");
    let design = project_task(&db, &product, &alpha, "design task");
    let correction = create_test_chore_manual(&db, &product, "correction").id;
    let hold_reason = "plan correction hold reason";
    write(
        &db,
        &format!(
            "INSERT INTO project_plan_holds (task_id, design_task_id, correction_work_item_id, pr_url, reason)
             VALUES ('{held}', '{design}', '{correction}', 'https://github.com/example/repo/pull/1', '{hold_reason}')"
        ),
    );

    // An in-review item whose pending review is held by focus mode.
    let review_root = make_in_review_chore(&db, &product, "https://github.com/example/repo/pull/2");
    run(&db, &review_root, ExecutionStatus::Completed);
    let review_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&review_root)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap()
        .id;
    db.set_dispatch_wait_reason(&review_exec, DISPATCH_WAIT_REASON_FOCUS_MODE)
        .unwrap();

    let focus_on = |project_id: &str| DispatchFocus {
        project_ids: [project_id.to_owned()].into_iter().collect(),
        ..Default::default()
    };
    let runtime_caption = |model: &Option<CachedProjection>, id: &str| -> Option<String> {
        model
            .as_ref()
            .unwrap()
            .tree()
            .task_runtimes
            .iter()
            .find(|r| r.work_item_id == id)
            .and_then(|r| r.dispatch_wait_label.clone())
    };

    db.set_project_plan_correction(true).unwrap();
    db.save_dispatch_focus(&focus_on(&alpha)).unwrap();

    let (mut model, mut folded_model) = (None, None);
    check(&db, &product, &mut model, NOW);
    check_folded(&db, &product, &mut folded_model, "cold read");
    assert_eq!(runtime_caption(&model, &held).as_deref(), Some(hold_reason));
    assert!(
        runtime_caption(&model, &review_root)
            .as_deref()
            .is_some_and(|caption| caption.contains("Alpha")),
        "expected Alpha in focus caption: {:?}",
        runtime_caption(&model, &review_root)
    );

    // Turning project_plan_correction off invalidates the board and drops the caption.
    db.set_project_plan_correction(false).unwrap();
    assert_eq!(check(&db, &product, &mut model, NOW), Refresh::Snapshot("broad_input"));
    check_folded(&db, &product, &mut folded_model, "project_plan_correction=false");
    assert_ne!(runtime_caption(&model, &held).as_deref(), Some(hold_reason));

    // Rewriting the same value writes no journal row.
    db.set_project_plan_correction(false).unwrap();
    assert_eq!(check(&db, &product, &mut model, NOW), Refresh::Incremental(0));

    // Turning project_plan_correction back on restores the caption.
    db.set_project_plan_correction(true).unwrap();
    assert_eq!(check(&db, &product, &mut model, NOW), Refresh::Snapshot("broad_input"));
    check_folded(&db, &product, &mut folded_model, "project_plan_correction=true");
    assert_eq!(runtime_caption(&model, &held).as_deref(), Some(hold_reason));

    // Changing the focus target invalidates the board and updates the target name.
    db.save_dispatch_focus(&focus_on(&beta)).unwrap();
    assert_eq!(check(&db, &product, &mut model, NOW), Refresh::Snapshot("broad_input"));
    check_folded(&db, &product, &mut folded_model, "focus=Beta");
    let beta_caption = runtime_caption(&model, &review_root).unwrap_or_default();
    assert!(
        beta_caption.contains("Beta") && !beta_caption.contains("Alpha"),
        "expected Beta and not Alpha in focus caption: {beta_caption}"
    );

    // Saving the unchanged focus writes no journal row.
    db.save_dispatch_focus(&focus_on(&beta)).unwrap();
    assert_eq!(check(&db, &product, &mut model, NOW), Refresh::Incremental(0));

    // Clearing focus invalidates the board.
    db.save_dispatch_focus(&DispatchFocus::default()).unwrap();
    assert_eq!(check(&db, &product, &mut model, NOW), Refresh::Snapshot("broad_input"));
    check_folded(&db, &product, &mut folded_model, "focus=cleared");
    let cleared_caption = runtime_caption(&model, &review_root).unwrap_or_default();
    assert!(
        !cleared_caption.contains("Beta"),
        "expected Beta to be cleared from focus caption: {cleared_caption}"
    );
}
