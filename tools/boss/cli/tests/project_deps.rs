//! Dependency identities and project graph coverage through the public CLI.
use anyhow::Result;
use boss_client::BossClient;
use boss_protocol::{AddDependencyInput, WorkItemPatch};
use common::{run_boss, run_boss_human};
use harness::{TestEngine, create_chore, create_product, create_project, create_task};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_order_hints_do_not_remove_tasks_from_the_frontier() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Relations").await?;
    let project = create_project(&mut client, &product.id, "Release").await?;
    let soft_only = create_task(&mut client, &product.id, &project.id, "Soft only").await?;
    let blocked = create_task(&mut client, &product.id, &project.id, "Blocked").await?;
    let prerequisite = create_task(&mut client, &product.id, &project.id, "Unfinished").await?;
    let db = engine.db()?;
    for (dependent, relation) in [
        (&soft_only.id, "merge_order"),
        (&blocked.id, "merge_order"),
        (&blocked.id, "blocks"),
    ] {
        // The public mutation API currently accepts only blocks; seed stored
        // hints directly to exercise how the CLI displays every relation.
        db.connect()?.execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, ?2, ?3, datetime('now'))",
            (dependent, &prerequisite.id, relation),
        )?;
    }

    let args = ["project", "deps", project.id.as_str()];
    let graph = run_boss(engine.socket_str(), &args)?;
    let edges = graph["edges"].as_array().unwrap();
    for (dependent, relation) in [
        (&soft_only.id, "merge_order"),
        (&blocked.id, "merge_order"),
        (&blocked.id, "blocks"),
    ] {
        let edge = edges
            .iter()
            .find(|edge| edge["dependent"]["id"] == *dependent && edge["relation"] == relation)
            .unwrap_or_else(|| panic!("missing {relation} edge for {dependent}: {graph}"));
        assert_eq!(edge["dependent"]["relation"], relation);
        assert_eq!(edge["prerequisite"]["relation"], relation);
    }
    let frontier = graph["frontier"].as_array().unwrap();
    assert!(frontier.iter().any(|item| item["id"] == soft_only.id), "{graph}");
    assert!(!frontier.iter().any(|item| item["id"] == blocked.id), "{graph}");

    let human = run_boss_human(engine.socket_str(), &args)?;
    for (dependent, relation) in [
        (&soft_only, "merge_order: merge-order hint (non-blocking)"),
        (&blocked, "blocks"),
    ] {
        assert!(
            human.contains(&format!(
                "{} <- {} ({}) [{relation}]",
                boss_protocol::short_id_label(dependent.short_id).unwrap(),
                boss_protocol::short_id_label(prerequisite.short_id).unwrap(),
                prerequisite.status,
            )),
            "{human}"
        );
    }
    let frontier = human.split_once("Unblocked frontier:\n").unwrap().1;
    assert!(frontier.contains("Soft only"), "{human}");
    assert!(!frontier.contains("Blocked"), "{human}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_graph_includes_external_edges_and_unblocked_frontier() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Graph").await?;
    let project = create_project(&mut client, &product.id, "Delivery").await?;
    let first = create_task(&mut client, &product.id, &project.id, "First").await?;
    let second = create_task(&mut client, &product.id, &project.id, "Second").await?;
    let independent = create_task(&mut client, &product.id, &project.id, "Independent").await?;
    let external = create_chore(&mut client, &product.id, "External gate").await?;
    let db = engine.db()?;
    for (dependent, prerequisite) in [(&second.id, &first.id), (&first.id, &external.id)] {
        db.add_dependency(AddDependencyInput {
            dependent: dependent.clone(),
            prerequisite: prerequisite.clone(),
            relation: None,
        })?;
    }
    let shown = run_boss(engine.socket_str(), &["task", "show", &first.id])?;
    assert_eq!(
        shown["dependencies"]["prerequisites"][0]["short_id"],
        external.short_id.unwrap()
    );
    assert_eq!(shown["dependencies"]["prerequisites"][0]["product_slug"], product.slug);
    assert_eq!(
        shown["dependencies"]["dependents"][0]["short_id"],
        second.short_id.unwrap()
    );
    assert_eq!(shown["dependencies"]["dependents"][0]["product_slug"], product.slug);
    let human = run_boss_human(engine.socket_str(), &["task", "show", &first.id])?;
    assert!(human.contains(&format!("T{}", external.short_id.unwrap())), "{human}");

    let args = ["project", "deps", project.id.as_str()];
    let graph = run_boss(engine.socket_str(), &args)?;
    let edges = graph["edges"].as_array().unwrap();
    assert_eq!(edges.len(), 2, "edges must be deduplicated: {graph}");
    assert!(
        edges
            .iter()
            .any(|edge| edge["prerequisite"]["product_slug"] == product.slug)
    );
    let frontier = graph["frontier"].as_array().unwrap();
    assert!(frontier.iter().any(|item| item["id"] == independent.id));
    assert!(
        !frontier
            .iter()
            .any(|item| item["id"] == first.id || item["id"] == second.id)
    );

    db.update_work_item(
        &external.id,
        WorkItemPatch {
            status: Some("done".into()),
            ..Default::default()
        },
    )?;
    let graph = run_boss(engine.socket_str(), &args)?;
    assert!(
        graph["frontier"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == first.id)
    );
    db.update_work_item(
        &first.id,
        WorkItemPatch {
            status: Some("done".into()),
            ..Default::default()
        },
    )?;
    let graph = run_boss(engine.socket_str(), &args)?;
    let frontier = graph["frontier"].as_array().unwrap();
    assert!(!frontier.iter().any(|item| item["id"] == first.id));
    assert!(frontier.iter().any(|item| item["id"] == second.id));
    let human = run_boss_human(engine.socket_str(), &args)?;
    assert!(
        human.contains(&format!(
            "T{} <- T{} (done) [blocks]",
            second.short_id.unwrap(),
            first.short_id.unwrap()
        )),
        "{human}"
    );
    assert!(human.contains("(done)"), "{human}");
    assert!(human.contains("Unblocked frontier:"), "{human}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontier_requires_every_prerequisite_and_includes_isolated_tasks() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product = create_product(&mut client, "Frontier").await?;
    let project = create_project(&mut client, &product.id, "Release").await?;
    let task = create_task(&mut client, &product.id, &project.id, "Ship").await?;
    let args = ["project", "deps", project.id.as_str()];
    let graph = run_boss(engine.socket_str(), &args)?;
    assert_eq!(graph["edges"].as_array().unwrap().len(), 0);
    assert!(
        graph["frontier"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == task.id)
    );
    let gates = [
        create_chore(&mut client, &product.id, "First gate").await?,
        create_chore(&mut client, &product.id, "Second gate").await?,
    ];
    let db = engine.db()?;
    for gate in &gates {
        db.add_dependency(AddDependencyInput {
            dependent: task.id.clone(),
            prerequisite: gate.id.clone(),
            relation: None,
        })?;
    }
    db.update_work_item(
        &gates[0].id,
        WorkItemPatch {
            status: Some("done".into()),
            ..Default::default()
        },
    )?;
    let graph = run_boss(engine.socket_str(), &args)?;
    assert!(
        !graph["frontier"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == task.id)
    );
    db.update_work_item(
        &gates[1].id,
        WorkItemPatch {
            status: Some("archived".into()),
            ..Default::default()
        },
    )?;
    let graph = run_boss(engine.socket_str(), &args)?;
    assert!(
        graph["frontier"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == task.id)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_product_dependencies_render_product_slug_and_name_on_every_cli_surface() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let boss = create_product(&mut client, "Boss").await?;
    let nativelink = create_product(&mut client, "NativeLink").await?;
    let project = create_project(&mut client, &boss.id, "Cutover").await?;
    let cutover = create_task(&mut client, &boss.id, &project.id, "Cut over workers").await?;
    let cache = create_chore(&mut client, &nativelink.id, "Upgrade cache").await?;

    let cache_qualified = format!("{}/T{}", nativelink.slug, cache.short_id.unwrap());
    let cutover_qualified = format!("{}/T{}", boss.slug, cutover.short_id.unwrap());

    run_boss(
        engine.socket_str(),
        &["task", "depend", "add", &cutover.id, &cache_qualified],
    )?;

    // 1. `boss task depend list` (human & JSON)
    let depend_list_human = run_boss_human(engine.socket_str(), &["task", "depend", "list", &cutover.id])?;
    assert!(
        depend_list_human.contains(&cache_qualified) && depend_list_human.contains("Upgrade cache"),
        "depend list must show cross-product slug and name:\n{depend_list_human}"
    );
    let depend_list_json = run_boss(engine.socket_str(), &["task", "depend", "list", &cutover.id])?;
    assert_eq!(
        depend_list_json["dependencies"]["prerequisites"][0]["product_slug"],
        nativelink.slug
    );
    assert_eq!(
        depend_list_json["dependencies"]["prerequisites"][0]["name"],
        "Upgrade cache"
    );

    // 2. `boss task show` & `boss chore show`
    let task_show_human = run_boss_human(engine.socket_str(), &["task", "show", &cutover.id])?;
    assert!(
        task_show_human.contains(&cache_qualified) && task_show_human.contains("Upgrade cache"),
        "task show must qualify cross-product prerequisite:\n{task_show_human}"
    );
    let chore_show_human = run_boss_human(engine.socket_str(), &["chore", "show", &cache.id])?;
    assert!(
        chore_show_human.contains(&cutover_qualified) && chore_show_human.contains("Cut over workers"),
        "chore show must qualify cross-product dependent:\n{chore_show_human}"
    );

    // 3. `--prerequisites-of` and `--dependents-of` across products
    let prereqs_human = run_boss_human(
        engine.socket_str(),
        &["task", "list", "--prerequisites-of", &cutover.id],
    )?;
    assert!(
        prereqs_human.contains(&cache_qualified) && prereqs_human.contains("Upgrade cache"),
        "task list --prerequisites-of must not hide cross-product prereq:\n{prereqs_human}"
    );
    let dependents_human = run_boss_human(engine.socket_str(), &["task", "list", "--dependents-of", &cache.id])?;
    assert!(
        dependents_human.contains(&cutover_qualified) && dependents_human.contains("Cut over workers"),
        "task list --dependents-of must not hide cross-product dependent:\n{dependents_human}"
    );
    let chore_prereqs_human = run_boss_human(
        engine.socket_str(),
        &["chore", "list", "--prerequisites-of", &cutover.id],
    )?;
    assert!(
        chore_prereqs_human.contains(&cache_qualified) && chore_prereqs_human.contains("Upgrade cache"),
        "chore list --prerequisites-of must show cross-product prereq:\n{chore_prereqs_human}"
    );

    // 4. `boss project deps`
    let project_deps_human = run_boss_human(engine.socket_str(), &["project", "deps", &project.id])?;
    assert!(
        project_deps_human.contains(&cache_qualified) && project_deps_human.contains("Upgrade cache"),
        "project deps must show cross-product slug and name:\n{project_deps_human}"
    );
    let project_deps_json = run_boss(engine.socket_str(), &["project", "deps", &project.id])?;
    assert!(
        !project_deps_json["frontier"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == cutover.id),
        "cutover must be held out of frontier while cross-product prereq is unfinished: {project_deps_json}"
    );
    Ok(())
}
