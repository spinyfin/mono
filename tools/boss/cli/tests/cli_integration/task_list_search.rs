//! Cross-product search and batch status through the real CLI and engine.
use anyhow::Result;
use boss_client::BossClient;
use common::{run_boss, run_boss_expect_failure, run_boss_human};
use harness::{TestEngine, create_chore, create_product, create_project, create_task};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn environment_product_scopes_search_and_ids_with_explicit_overrides() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let alpha = create_product(&mut client, "Alpha").await?;
    let beta = create_product(&mut client, "Beta").await?;
    let a = create_chore(&mut client, &alpha.id, "Shared alpha").await?;
    let b = create_chore(&mut client, &beta.id, "Shared beta").await?;
    let outside = create_chore(&mut client, &beta.id, "Outside").await?;
    assert_eq!(a.short_id, b.short_id);
    let run = |flags: &[&str], product: &str| {
        std::process::Command::new(common::boss_binary())
            .args([
                "--json",
                "--no-input",
                "--no-autostart",
                "--socket-path",
                engine.socket_str(),
                "task",
                "list",
            ])
            .args(flags)
            .env("BOSS_PRODUCT", product)
            .output()
    };
    let short = a.short_id.unwrap().to_string();
    for flags in [vec!["--ids", &short], vec!["--match", "Shared"]] {
        let output = run(&flags, &alpha.slug)?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(value["tasks"].as_array().unwrap().len(), 1, "{value}");
        assert_eq!(value["tasks"][0]["id"], a.id);
        let output = run(&flags, "unknown-product")?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("unknown product"));
        let mut explicit = flags.clone();
        explicit.extend(["--product", &beta.slug]);
        for env in [alpha.slug.as_str(), "unknown-product"] {
            let output = run(&explicit, env)?;
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(value["tasks"].as_array().unwrap().len(), 1, "{value}");
            assert_eq!(value["tasks"][0]["id"], b.id);
        }
    }
    let outside_short = outside.short_id.unwrap().to_string();
    let output = run(&["--ids", &outside_short], &alpha.slug)?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no matching row"));
    for env in [alpha.slug.as_str(), "unknown-product"] {
        let output = run(&["--all-products", "--match", "Shared"], env)?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let rows = value["tasks"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| row["id"] == a.id));
        assert!(rows.iter().any(|row| row["id"] == b.id));
        let output = run(&["--all-products", "--ids", &short], env)?;
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("ambiguous") && error.contains(&a.id) && error.contains(&b.id),
            "{error}"
        );
        let output = run(&["--all-products", "--ids", &outside_short], env)?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(value["tasks"][0]["id"], outside.id);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn searches_products_and_composes_filters() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let alpha = create_product(&mut client, "Alpha").await?;
    let beta = create_product(&mut client, "Beta").await?;
    let project = create_project(&mut client, &alpha.id, "Project").await?;
    let task = create_task(&mut client, &alpha.id, &project.id, "Shared fix").await?;
    let chore = create_chore(&mut client, &beta.id, "Shared cleanup").await?;
    create_chore(&mut client, &beta.id, "Unrelated").await?;

    let found = run_boss(engine.socket_str(), &["task", "list", "--match", "SHARED"])?;
    let rows = found["tasks"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|r| r["id"] == task.id && r["product_slug"] == alpha.slug)
    );
    assert!(
        rows.iter()
            .any(|r| r["id"] == chore.id && r["product_slug"] == beta.slug)
    );

    let filtered = run_boss(
        engine.socket_str(),
        &[
            "task",
            "list",
            "--all-products",
            "--match",
            "shared",
            "--kind",
            "chore",
            "--created-since",
            "24h",
            "--status",
            "todo",
            "--limit",
            "1",
        ],
    )?;
    assert_eq!(filtered["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["tasks"][0]["id"], chore.id);
    let future = run_boss(
        engine.socket_str(),
        &[
            "task",
            "list",
            "--all-products",
            "--created-since",
            "2100-01-01T00:00:00Z",
        ],
    )?;
    assert!(future["tasks"].as_array().unwrap().is_empty());
    let limited = run_boss(engine.socket_str(), &["task", "list", "--all-products", "--limit", "1"])?;
    assert_eq!(limited["tasks"].as_array().unwrap().len(), 1);
    let human = run_boss_human(
        engine.socket_str(),
        &["task", "list", "--all-products", "--match", "shared"],
    )?;
    assert!(human.contains("PRODUCT") && human.contains(&alpha.slug) && human.contains(&beta.slug));
    let scoped = run_boss(engine.socket_str(), &["task", "list", "--product", &beta.slug])?;
    assert!(
        scoped["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["product_slug"] == beta.slug)
    );
    let mismatch = run_boss_expect_failure(
        engine.socket_str(),
        &["task", "list", "--product", &beta.slug, "--project", &project.id],
    )?;
    assert!(mismatch.contains("belongs to"), "{mismatch}");
    for flags in [
        vec!["--all-products", "--product", &alpha.slug],
        vec!["--all-products", "--kind", "bogus"],
        vec!["--all-products", "--created-since", "yesterday-ish"],
    ] {
        let mut args = vec!["task", "list"];
        args.extend(flags);
        run_boss_expect_failure(engine.socket_str(), &args)?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_ids_span_products_validate_existence_and_deduplicate() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let alpha = create_product(&mut client, "Alpha").await?;
    let beta = create_product(&mut client, "Beta").await?;
    let a = create_chore(&mut client, &alpha.id, "First").await?;
    let b = create_chore(&mut client, &beta.id, "Second").await?;
    let selectors = format!(
        "{}/{},{}/{},{}",
        alpha.slug,
        a.short_id.unwrap(),
        beta.slug,
        b.short_id.unwrap(),
        a.id
    );
    let result = run_boss(engine.socket_str(), &["task", "list", "--ids", &selectors])?;
    assert_eq!(result["tasks"].as_array().unwrap().len(), 2);
    let empty = run_boss(
        engine.socket_str(),
        &["task", "list", "--ids", &selectors, "--kind", "revision"],
    )?;
    assert!(empty["tasks"].as_array().unwrap().is_empty());
    let missing = format!("{selectors},alpha/999999,beta/999998");
    let error = run_boss_expect_failure(engine.socket_str(), &["task", "list", "--ids", &missing])?;
    assert!(error.contains("alpha/999999") && error.contains("beta/999998"));
    run_boss_expect_failure(
        engine.socket_str(),
        &["task", "list", "--ids", &selectors, "--product", &alpha.id],
    )?;
    // A bare number shared by two products must never silently pick one.
    let error = run_boss_expect_failure(
        engine.socket_str(),
        &[
            "task",
            "list",
            "--all-products",
            "--ids",
            &a.short_id.unwrap().to_string(),
        ],
    )?;
    assert!(error.contains("ambig"), "{error}");
    run_boss(engine.socket_str(), &["task", "delete", &b.id])?;
    let error = run_boss_expect_failure(
        engine.socket_str(),
        &[
            "task",
            "list",
            "--all-products",
            "--ids",
            &a.short_id.unwrap().to_string(),
        ],
    )?;
    assert!(
        error.contains("ambig") && error.contains(&a.id) && error.contains(&b.id),
        "{error}"
    );
    let error = run_boss_expect_failure(
        engine.socket_str(),
        &[
            "task",
            "list",
            "--all-products",
            "--ids",
            &a.short_id.unwrap().to_string(),
            "--deleted",
        ],
    )?;
    assert!(error.contains("ambig"), "{error}");
    let live = run_boss(engine.socket_str(), &["task", "list", "--ids", &selectors])?;
    assert_eq!(live["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(live["tasks"][0]["id"], a.id);
    let deleted = run_boss(engine.socket_str(), &["task", "list", "--ids", &selectors, "--deleted"])?;
    assert_eq!(deleted["tasks"].as_array().unwrap().len(), 2);
    assert!(
        deleted["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == b.id && !r["deleted_at"].is_null())
    );
    let listed = run_boss(engine.socket_str(), &["task", "list", "--all-products", "--deleted"])?;
    for row in deleted["tasks"].as_array().unwrap() {
        let list_row = listed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == row["id"])
            .unwrap();
        for field in ["id", "status", "pr_url", "product_slug"] {
            assert_eq!(row.get(field), list_row.get(field), "{field}");
        }
        assert_eq!(row, list_row, "ID reads use the same list projection");
    }
    let qualified = format!("{}/{}", beta.slug, b.short_id.unwrap());
    let row = run_boss(engine.socket_str(), &["task", "list", "--ids", &qualified, "--deleted"])?;
    assert_eq!(row["tasks"][0]["id"], b.id);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_filters_before_transfer_and_limits_newest_across_products() -> Result<()> {
    use boss_protocol::{FrontendEvent, FrontendRequest, TaskKind, TaskListQuery};
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let alpha = create_product(&mut client, "Alpha").await?;
    let beta = create_product(&mut client, "Beta").await?;
    let old = create_chore(&mut client, &alpha.id, "Old").await?;
    let newest = create_chore(&mut client, &beta.id, "Newest").await?;
    let db = engine.db()?;
    let conn = db.connect()?;
    conn.execute(
        "UPDATE tasks SET created_at = ?1, description = ?2 WHERE id = ?3",
        ["99", &"x".repeat(500_000), &old.id],
    )?;
    conn.execute(
        "UPDATE tasks SET created_at = ?1 WHERE id = ?2",
        ["1970-01-01T00:01:40Z", &newest.id],
    )?;
    drop(conn);
    let limited = run_boss(engine.socket_str(), &["task", "list", "--all-products", "--limit", "1"])?;
    assert_eq!(limited["tasks"][0]["id"], newest.id);
    for (product, query, expected) in [
        (&alpha, TaskListQuery::default(), vec![old.id.clone()]),
        (
            &alpha,
            TaskListQuery {
                selector: Some(old.id.clone()),
                ..Default::default()
            },
            vec![old.id.clone()],
        ),
        (
            &alpha,
            TaskListQuery {
                selector: Some("task_missing".into()),
                ..Default::default()
            },
            vec![],
        ),
        (
            &alpha,
            TaskListQuery {
                selector: Some("999999".into()),
                ..Default::default()
            },
            vec![],
        ),
        (
            &beta,
            TaskListQuery {
                match_term: Some("NEWEST".into()),
                kinds: vec![TaskKind::Chore],
                created_since: Some(100),
                ..Default::default()
            },
            vec![newest.id.clone()],
        ),
        (
            &alpha,
            TaskListQuery {
                match_term: Some("newest".into()),
                ..Default::default()
            },
            vec![],
        ),
        (
            &beta,
            TaskListQuery {
                kinds: vec![TaskKind::Revision],
                ..Default::default()
            },
            vec![],
        ),
        (
            &alpha,
            TaskListQuery {
                created_since: Some(100),
                ..Default::default()
            },
            vec![],
        ),
    ] {
        let response = client
            .send_request(&FrontendRequest::ListTasks {
                product_id: product.id.clone(),
                project_id: None,
                dep_filter: None,
                include_deleted: true,
                query,
            })
            .await?;
        let wire_bytes = serde_json::to_vec(&response)?.len();
        let FrontendEvent::TasksList { tasks, .. } = response else {
            panic!("unexpected response: {response:?}")
        };
        assert_eq!(tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), expected);
        if expected.is_empty() {
            assert!(wire_bytes < 1000, "empty RPC result transferred {wire_bytes} bytes");
        } else if expected == [old.id.clone()] {
            assert!(wire_bytes > 500_000);
        }
        println!("{}: {} rows, {wire_bytes} response bytes", product.slug, tasks.len());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_and_chore_list_updated_since_filters_at_boundary_and_accepts_all_time_formats() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "UpdatedSince").await?;
    let project = create_project(&mut client, &product.id, "Project").await?;

    let before_task = create_task(&mut client, &product.id, &project.id, "Before cutoff task").await?;
    let exact_chore = create_chore(&mut client, &product.id, "Exact boundary chore").await?;
    let after_chore = create_chore(&mut client, &product.id, "After cutoff chore").await?;

    // Pin deterministic UTC date boundary: 2026-07-01T00:00:00Z == 1_782_864_000.
    let cutoff: i64 = 1_782_864_000;
    let db = engine.db()?;
    let conn = db.connect()?;
    // Pin every pre-existing row (including the project's auto-created design task)
    // before the cutoff so only our explicit fixtures control boundary membership.
    conn.execute(
        "UPDATE tasks SET updated_at = ?1 WHERE product_id = ?2",
        [(cutoff - 10).to_string(), product.id.clone()],
    )?;
    conn.execute(
        "UPDATE tasks SET updated_at = ?1 WHERE id = ?2",
        [(cutoff - 1).to_string(), before_task.id.clone()],
    )?;
    conn.execute(
        "UPDATE tasks SET updated_at = ?1 WHERE id = ?2",
        [cutoff.to_string(), exact_chore.id.clone()],
    )?;
    conn.execute(
        "UPDATE tasks SET updated_at = ?1 WHERE id = ?2",
        [(cutoff + 60).to_string(), after_chore.id.clone()],
    )?;
    drop(conn);

    // Test every documented format against the exact boundary on `boss task list`:
    // epoch seconds, epoch ms, RFC3339, and date-only YYYY-MM-DD.
    for spec in [
        cutoff.to_string(),
        (cutoff * 1_000).to_string(),
        "2026-07-01T00:00:00Z".to_owned(),
        "2026-07-01".to_owned(),
    ] {
        let listed = run_boss(
            engine.socket_str(),
            &["task", "list", "--product", &product.slug, "--updated-since", &spec],
        )?;
        let rows = listed["tasks"].as_array().expect("tasks array");
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert!(
            !ids.contains(&before_task.id.as_str()),
            "spec={spec}: before-cutoff row leaked: {ids:?}"
        );
        assert!(
            ids.contains(&exact_chore.id.as_str()),
            "spec={spec}: exact-boundary row missing: {ids:?}"
        );
        assert!(
            ids.contains(&after_chore.id.as_str()),
            "spec={spec}: after-cutoff row missing: {ids:?}"
        );
        for row in rows {
            assert!(
                row["updated_at"].as_str().is_some_and(|s| !s.is_empty()),
                "updated_at must be present in task list JSON: {row}"
            );
        }
    }

    // Same boundary check on `boss chore list --updated-since` (with an older chore excluded).
    let old_chore = create_chore(&mut client, &product.id, "Old chore").await?;
    let conn = db.connect()?;
    conn.execute(
        "UPDATE tasks SET updated_at = ?1 WHERE id = ?2",
        [(cutoff - 1).to_string(), old_chore.id.clone()],
    )?;
    drop(conn);

    let chores_listed = run_boss(
        engine.socket_str(),
        &[
            "chore",
            "list",
            "--product",
            &product.slug,
            "--updated-since",
            "2026-07-01",
        ],
    )?;
    let chore_rows = chores_listed["chores"].as_array().expect("chores array");
    let chore_ids: Vec<&str> = chore_rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert!(!chore_ids.contains(&old_chore.id.as_str()), "{chore_ids:?}");
    assert!(chore_ids.contains(&exact_chore.id.as_str()), "{chore_ids:?}");
    assert!(chore_ids.contains(&after_chore.id.as_str()), "{chore_ids:?}");
    for row in chore_rows {
        assert!(
            row["updated_at"].as_str().is_some_and(|s| !s.is_empty()),
            "updated_at must be present in chore list JSON: {row}"
        );
    }

    // Relative duration formats (`30m`, `6h`, `2d`) against real current wall clock.
    let fresh = create_chore(&mut client, &product.id, "Just updated chore").await?;
    let rel_task = run_boss(
        engine.socket_str(),
        &["task", "list", "--product", &product.slug, "--updated-since", "30m"],
    )?;
    let rel_task_ids: Vec<&str> = rel_task["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(rel_task_ids, vec![fresh.id.as_str()]);

    let rel_chore = run_boss(
        engine.socket_str(),
        &["chore", "list", "--product", &product.slug, "--updated-since", "6h"],
    )?;
    let rel_chore_ids: Vec<&str> = rel_chore["chores"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(rel_chore_ids, vec![fresh.id.as_str()]);

    // Invalid time bound fails with a usage error on both task and chore list.
    for verb in ["task", "chore"] {
        run_boss_expect_failure(
            engine.socket_str(),
            &[
                verb,
                "list",
                "--product",
                &product.slug,
                "--updated-since",
                "not-a-time",
            ],
        )?;
    }
    Ok(())
}
