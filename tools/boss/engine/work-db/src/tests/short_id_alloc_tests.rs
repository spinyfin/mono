//! Per-product `short_id` allocator: concurrent allocation, independent
//! per-product sequences, deterministic backfill, the partial unique index,
//! and protocol-struct wire round-trips.

use super::*;

/// Two threads creating chores against the same `WorkDb` (and the
/// same product) must each get a distinct `short_id`. The
/// allocator is wrapped in SQLite's per-write serialisation
/// (`BEGIN IMMEDIATE` + `busy_timeout`), so the test asserts the
/// emergent property: N parallel inserts produce N distinct,
/// gap-free ids starting at 1.
#[test]
fn allocator_concurrent_inserts_produce_distinct_short_ids() {
    // Must use an on-disk database: WAL mode (which serialises
    // concurrent writers via busy_timeout) is incompatible with
    // SQLite's shared-cache in-memory mode.
    let (_dir, path) = disk_db_path("short-id-concurrent");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:concurrent.git"));

    const N: usize = 16;
    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        let db = db.clone();
        let product_id = product.id.clone();
        handles.push(std::thread::spawn(move || {
            create_test_chore_manual(&db, product_id, format!("c{i}"))
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let conn = db.connect().unwrap();
    // Collect every `short_id` for this product across both tables
    // (the per-product sequence is shared by `tasks` and
    // `projects`; the single `projects` row from `create_product`
    // doesn't create one, but the product itself does not — only
    // the design task for a project would, and we created no
    // project here). The N chores should occupy a contiguous run
    // starting at 1.
    let mut ids: Vec<i64> = conn
        .prepare("SELECT short_id FROM tasks WHERE product_id = ?1 AND short_id IS NOT NULL")
        .unwrap()
        .query_map([&product.id], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    ids.sort();
    assert_eq!(ids, (1..=N as i64).collect::<Vec<_>>(), "ids: {ids:?}");

    // The counter has advanced past every id we just observed.
    let next: i64 = conn
        .query_row(
            "SELECT next_value FROM short_id_sequences WHERE product_id = ?1",
            [&product.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(next, N as i64 + 1);

    drop(conn);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("sqlite3-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite3-shm"));
}

/// Two products run independent sequences: each starts at 1, and
/// the per-product counter increments only on inserts against
/// that product.
#[test]
fn allocator_per_product_sequences_are_independent() {
    let path = temp_db_path("short-id-per-product");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let boss = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let flunge = create_test_product_with_repo(&db, "Flunge", Some("git@example.com:flunge.git"));

    let mk_chore = |product_id: &str, name: &str| create_test_chore_manual(&db, product_id, name);

    let b1 = mk_chore(&boss.id, "b1");
    let f1 = mk_chore(&flunge.id, "f1");
    let b2 = mk_chore(&boss.id, "b2");
    let f2 = mk_chore(&flunge.id, "f2");

    let conn = db.connect().unwrap();
    let short = |id: &str| -> i64 {
        conn.query_row("SELECT short_id FROM tasks WHERE id = ?1", [id], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(short(&b1.id), 1);
    assert_eq!(short(&b2.id), 2);
    assert_eq!(short(&f1.id), 1);
    assert_eq!(short(&f2.id), 2);

    drop(conn);
    let _ = std::fs::remove_file(path);
}

/// The partial unique index `(product_id, short_id) WHERE
/// short_id IS NOT NULL` is the belt-and-braces guard from design
/// Q3 / Q8: a manual SQL insert that collides with an existing
/// per-product `short_id` must be rejected.
#[test]
fn unique_short_id_index_rejects_manual_duplicate() {
    let path = temp_db_path("short-id-index-conflict");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "c1");
    let existing_short: i64 = {
        let conn = db.connect().unwrap();
        conn.query_row("SELECT short_id FROM tasks WHERE id = ?1", [&chore.id], |row| {
            row.get(0)
        })
        .unwrap()
    };

    // Same `short_id` on a DIFFERENT product is allowed — the
    // uniqueness invariant is `(product_id, short_id)`, not
    // global. Created before the raw connection below so this
    // doesn't nest a `db.` call inside an open `db.connect()` guard.
    let other = create_test_product_with_repo(&db, "Flunge", None);

    // Try to hand-roll a second `tasks` row with the same
    // (product_id, short_id) — the partial unique index must
    // refuse it.
    let conn = db.connect().unwrap();
    let now = now_string();
    let manual_id = next_id("task");
    let err = conn
            .execute(
                "INSERT INTO tasks (id, product_id, project_id, kind, name, description, status, ordinal, pr_url, deleted_at, created_at, updated_at, autostart, priority, created_via, short_id)
                 VALUES (?1, ?2, NULL, 'chore', 'dupe', '', 'todo', NULL, NULL, NULL, ?3, ?3, 0, 'medium', 'test', ?4)",
                params![manual_id, product.id, now, existing_short],
            )
            .unwrap_err()
            .to_string();
    assert!(
        err.contains("UNIQUE constraint failed"),
        "expected UNIQUE constraint failure, got: {err}",
    );

    let other_manual_id = next_id("task");
    conn.execute(
            "INSERT INTO tasks (id, product_id, project_id, kind, name, description, status, ordinal, pr_url, deleted_at, created_at, updated_at, autostart, priority, created_via, short_id)
             VALUES (?1, ?2, NULL, 'chore', 'cross-product', '', 'todo', NULL, NULL, NULL, ?3, ?3, 0, 'medium', 'test', ?4)",
            params![other_manual_id, other.id, now, existing_short],
        )
        .expect("same short_id on a different product must be permitted");

    drop(conn);
    let _ = std::fs::remove_file(path);
}

/// Ideas draw from `idea_short_id_sequences`, independent of the shared
/// tasks/projects `short_id_sequences` counter.
#[test]
fn idea_short_ids_use_independent_per_product_sequence() {
    let path = temp_db_path("idea-short-id-independent");
    let db = crate::test_support::open_with_cached_schema(path).unwrap();
    let boss = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let flunge = create_test_product_with_repo(&db, "Flunge", Some("git@example.com:flunge.git"));

    let chore = create_test_chore_manual(&db, boss.id.clone(), "a chore");
    assert_eq!(chore.short_id, Some(1));

    let i1 = db
        .create_idea(
            CreateIdeaInput::builder()
                .product_id(&boss.id)
                .name("first idea")
                .created_via("test")
                .build(),
        )
        .unwrap();
    let i2 = db
        .create_idea(
            CreateIdeaInput::builder()
                .product_id(&boss.id)
                .name("second idea")
                .created_via("test")
                .build(),
        )
        .unwrap();
    let other = db
        .create_idea(
            CreateIdeaInput::builder()
                .product_id(&flunge.id)
                .name("other product")
                .created_via("test")
                .build(),
        )
        .unwrap();

    assert_eq!(i1.short_id, Some(1), "ideas start at 1 even when chores exist");
    assert_eq!(i2.short_id, Some(2));
    assert_eq!(other.short_id, Some(1));

    {
        let conn = db.connect().unwrap();
        let next: i64 = conn
            .query_row(
                "SELECT next_value FROM idea_short_id_sequences WHERE product_id = ?1",
                [&boss.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(next, 3);
        let task_next: i64 = conn
            .query_row(
                "SELECT next_value FROM short_id_sequences WHERE product_id = ?1",
                [&boss.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(task_next, 2, "idea inserts must not advance the task sequence");
        let allocated = allocate_idea_short_id(&conn, &boss.id).unwrap();
        assert_eq!(allocated, 3);
    }
}

/// `create_project` allocates a `short_id` for the project row
/// AND for the auto-spawned design task, both drawn from the
/// per-product sequence (Q1: tasks and projects share a counter).
#[test]
fn create_project_assigns_short_ids_to_project_and_design_task() {
    let path = temp_db_path("short-id-project-design");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", None);
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "P".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();

    let conn = db.connect().unwrap();
    let project_short: i64 = conn
        .query_row("SELECT short_id FROM projects WHERE id = ?1", [&project.id], |row| {
            row.get(0)
        })
        .unwrap();
    let design_short: i64 = conn
        .query_row(
            "SELECT short_id FROM tasks WHERE project_id = ?1 AND kind = 'design'",
            [&project.id],
            |row| row.get(0),
        )
        .unwrap();
    // The project row is inserted before its design task, so it
    // gets the lower number.
    assert_eq!(project_short, 1);
    assert_eq!(design_short, 2);

    drop(conn);
    let _ = std::fs::remove_file(path);
}

/// `create_chore` returns a `Task` struct with `short_id` populated.
/// This is the end-to-end wire test: the protocol struct carries the
/// field through the full engine → protocol round-trip.
#[test]
fn create_chore_protocol_struct_carries_short_id() {
    let path = temp_db_path("short-id-wire-task");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);

    let chore = create_test_chore_manual(&db, product.id.clone(), "wire-test");
    assert_eq!(chore.short_id, Some(1), "first chore in product gets short_id 1");

    // A second chore in the same product gets the next number.
    let chore2 = create_test_chore_manual(&db, product.id.clone(), "wire-test-2");
    assert_eq!(chore2.short_id, Some(2));

    // `list_chores` also surfaces the field (exercises the SELECT path).
    let fetched = db.list_chores(&product.id, None, false).unwrap();
    assert_eq!(fetched[0].short_id, Some(1));

    let _ = std::fs::remove_file(path);
}

/// `create_project` returns a `Project` struct with `short_id` populated.
#[test]
fn create_project_protocol_struct_carries_short_id() {
    let path = temp_db_path("short-id-wire-project");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", None);

    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Wire Project".into(),
            description: None,
            goal: None,
            autostart: false,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    // Project gets short_id = 1; its auto-spawned design task gets 2.
    assert_eq!(project.short_id, Some(1));

    // `get_project` also surfaces the field.
    let fetched = db.get_project(&project.id).unwrap();
    assert_eq!(fetched.short_id, Some(1));

    let _ = std::fs::remove_file(path);
}

/// `list_tasks_for_product` (used by WorkTree / Subscribe) carries
/// `short_id` in every returned `Task`.
#[test]
fn work_tree_tasks_carry_short_id() {
    let path = temp_db_path("short-id-wire-worktree");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product(&db);

    create_test_chore_manual(&db, product.id.clone(), "c1");

    let tree = db.get_work_tree(&product.id).unwrap();
    let chore = &tree.chores[0];
    assert_eq!(chore.short_id, Some(1), "WorkTree chore carries short_id");

    let _ = std::fs::remove_file(path);
}

/// Shared choke point: a globally unique short id resolves without a
/// product scope.
#[test]
fn resolve_work_item_ref_unique_short_id() {
    let path = temp_db_path("resolve-unique-short-id");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let product = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "only one");
    let n = chore.short_id.expect("short_id");
    let primary = db.resolve_work_item_ref(&format!("T{n}")).unwrap();
    assert_eq!(primary, chore.id);
    // Bare and hash forms too.
    assert_eq!(db.resolve_work_item_ref(&n.to_string()).unwrap(), chore.id);
    assert_eq!(db.resolve_work_item_ref(&format!("#{n}")).unwrap(), chore.id);
    let _ = std::fs::remove_file(path);
}

/// Ambiguous short ids hard-error listing every candidate — never pick one.
#[test]
fn resolve_work_item_ref_ambiguous_short_id_lists_candidates() {
    let path = temp_db_path("resolve-ambiguous-short-id");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let boss = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let flunge = create_test_product_with_repo(&db, "Flunge", Some("git@example.com:flunge.git"));
    let b = create_test_chore_manual(&db, boss.id.clone(), "Boss side");
    let f = create_test_chore_manual(&db, flunge.id.clone(), "Flunge side");
    assert_eq!(b.short_id, f.short_id);
    let n = b.short_id.expect("short_id");
    let err = db.resolve_work_item_ref(&format!("T{n}")).unwrap_err().to_string();
    assert!(err.contains("ambiguous"), "err={err}");
    assert!(
        err.contains(boss_protocol::WORK_ITEM_ID_AMBIGUOUS_MARKER),
        "err must carry the stable ambiguity marker: {err}"
    );
    assert!(
        err.contains("slug/n") || err.contains("slug/"),
        "err should mention slug/n form: {err}"
    );
    assert!(err.contains(&b.id) && err.contains(&f.id), "err={err}");
    assert!(
        err.contains(&format!("product={} ({}, {})", boss.slug, boss.name, boss.id)),
        "ambiguity error must include Boss slug, name, and id: {err}"
    );
    assert!(
        err.contains(&format!("product={} ({}, {})", flunge.slug, flunge.name, flunge.id)),
        "ambiguity error must include Flunge slug, name, and id: {err}"
    );
    let _ = std::fs::remove_file(path);
}

/// Missing short ids hard-error as could-not-resolve, not a quiet None.
#[test]
fn resolve_work_item_ref_missing_short_id_is_error() {
    let path = temp_db_path("resolve-missing-short-id");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let _ = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let err = db
        .resolve_work_item_ref(&format!("T{}", 999_999))
        .unwrap_err()
        .to_string();
    assert!(err.contains("could not resolve"), "err={err}");
    assert!(
        err.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER),
        "err must carry the stable not-found marker: {err}"
    );
    let _ = std::fs::remove_file(path);
}

/// Strict resolve rejects opaque garbage that the permissive form would
/// pass through unchanged (the empty-result misdiagnosis class).
#[test]
fn resolve_work_item_ref_strict_rejects_opaque_typo() {
    let path = temp_db_path("resolve-strict-opaque");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let _ = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let err = db
        .resolve_work_item_ref_strict("not_a_real_id_typo")
        .unwrap_err()
        .to_string();
    assert!(err.contains("could not resolve"), "err={err}");
    // Permissive form still passes opaque input through.
    assert_eq!(
        db.resolve_work_item_ref("not_a_real_id_typo").unwrap(),
        "not_a_real_id_typo"
    );
    let _ = std::fs::remove_file(path);
}

/// Cross-product slug/n form resolves unambiguously.
#[test]
fn resolve_work_item_ref_product_scoped_slug_form() {
    let path = temp_db_path("resolve-slug-form");
    let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
    let boss = create_test_product_with_repo(&db, "Boss", Some("git@example.com:boss.git"));
    let flunge = create_test_product_with_repo(&db, "Flunge", Some("git@example.com:flunge.git"));
    let b = create_test_chore_manual(&db, boss.id.clone(), "Boss side");
    let _f = create_test_chore_manual(&db, flunge.id.clone(), "Flunge side");
    let n = b.short_id.expect("short_id");
    let primary = db.resolve_work_item_ref(&format!("{}/{n}", boss.slug)).unwrap();
    assert_eq!(primary, b.id);
    let prefixed = db.resolve_work_item_ref(&format!("{}/T{n}", boss.slug)).unwrap();
    assert_eq!(prefixed, b.id);
    let _ = std::fs::remove_file(path);
}

fn cand(id: &str, product_id: &str, product_name: &str, name: &str, status: &str) -> ShortIdCandidate {
    ShortIdCandidate {
        id: id.into(),
        product: ShortIdCandidateProduct {
            id: product_id.into(),
            slug: product_name.to_ascii_lowercase(),
            name: product_name.into(),
        },
        name: name.into(),
        status: status.into(),
    }
}

#[test]
fn chat_short_id_does_not_prefer_a_viewed_product() {
    let candidates = vec![
        cand("task_boss", "prod_boss", "Boss", "done in Boss", "done"),
        cand("task_isse", "prod_isse", "isse", "live in isse", "active"),
    ];
    match resolve_short_id_in_context("T42", candidates, None) {
        ContextualShortIdResolution::Ambiguous { selector, candidates } => {
            assert_eq!(selector, "T42");
            let ids: Vec<&str> = candidates.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(
                ids,
                vec!["task_isse", "task_boss"],
                "must stay ambiguous with live candidates ordered first"
            );
        }
        other => panic!("mixed-status candidates across products must stay ambiguous, got {other:?}"),
    }
}

#[test]
fn chat_short_id_conversation_product_beats_live_tie() {
    let candidates = vec![
        cand("task_boss", "prod_boss", "Boss", "Boss row", "active"),
        cand("task_isse", "prod_isse", "isse", "isse row", "active"),
    ];
    match resolve_short_id_in_context("T1", candidates, Some("prod_isse")) {
        ContextualShortIdResolution::Resolved(id) => assert_eq!(id, "task_isse"),
        other => panic!("conversation product must win, got {other:?}"),
    }
}

#[test]
fn chat_short_id_mixed_status_stays_ambiguous_with_live_first() {
    let candidates = vec![
        cand("task_flunge", "prod_flunge", "Flunge", "done in Flunge", "done"),
        cand("task_boss", "prod_boss", "Boss", "done in Boss", "done"),
        cand("task_isse", "prod_isse", "isse", "live in isse", "active"),
    ];
    match resolve_short_id_in_context("T42", candidates, None) {
        ContextualShortIdResolution::Ambiguous { selector, candidates } => {
            assert_eq!(selector, "T42");
            let ids: Vec<&str> = candidates.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(
                ids,
                vec!["task_isse", "task_flunge", "task_boss"],
                "live candidate should sort ahead of done rows without auto-resolving"
            );
        }
        other => panic!("single live candidate across products must stay ambiguous, got {other:?}"),
    }
}

#[test]
fn chat_short_id_true_ambiguity_keeps_picker_candidates() {
    let candidates = vec![
        cand("task_boss", "prod_boss", "Boss", "Boss row", "active"),
        cand("task_isse", "prod_isse", "isse", "isse row", "todo"),
    ];
    match resolve_short_id_in_context("T1", candidates, None) {
        ContextualShortIdResolution::Ambiguous { selector, candidates } => {
            assert_eq!(selector, "T1");
            assert_eq!(candidates.len(), 2);
            let message = format_short_id_ambiguous_user_message(&selector, &candidates);
            assert_eq!(message, "T1 exists in Boss and isse — which one?");
            assert!(!message.contains("task_"));
            assert!(!message.contains("prod_"));
            assert!(!message.contains("--product"));
            assert!(!message.to_lowercase().contains("friendly"));
        }
        other => panic!("true ambiguity must keep the picker, got {other:?}"),
    }
}

#[test]
fn chat_short_id_user_message_joins_three_products() {
    let candidates = vec![
        cand("task_a", "prod_a", "Flunge", "a", "active"),
        cand("task_b", "prod_b", "Boss", "b", "active"),
        cand("task_c", "prod_c", "isse", "c", "active"),
    ];
    let message = format_short_id_ambiguous_user_message("T42", &candidates);
    assert_eq!(message, "T42 exists in Flunge, Boss and isse — which one?");
}
