//! Edges that cross products, driven through the public CLI.
use anyhow::Result;
use boss_client::BossClient;
use boss_protocol::{FrontendEvent, FrontendRequest, Product, Task};
use common::{run_boss, run_boss_expect_failure, run_boss_human};
use harness::{TestEngine, create_chore, create_product, create_project, create_task};
use serde_json::Value;

/// `<slug>/T<n>`, how a peer from another product is written.
fn qualified(product: &Product, item: &Task) -> String {
    format!("{}/T{}", product.slug, item.short_id.unwrap())
}

fn row<'a>(listing: &'a Value, key: &str, id: &str) -> &'a Value {
    listing[key]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == id))
        .unwrap_or_else(|| panic!("{id} missing from {key}: {listing}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_dependency_surface_names_a_peer_from_another_product() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let socket = engine.socket_str();
    let mut client = BossClient::connect_socket(socket).await?;
    let home = create_product(&mut client, "Harbor").await?;
    let other = create_product(&mut client, "Lighthouse").await?;
    let project = create_project(&mut client, &home.id, "Delivery").await?;
    let cutover = create_task(&mut client, &home.id, &project.id, "Cutover").await?;
    let remote = create_chore(&mut client, &other.id, "Remote cache").await?;
    let remote_project = create_project(&mut client, &other.id, "Remote rollout").await?;
    for prerequisite in [&remote.id, &remote_project.id] {
        run_boss(socket, &["task", "depend", "add", &cutover.id, prerequisite])?;
    }
    let label = qualified(&other, &remote);

    let listed = run_boss(socket, &["task", "depend", "list", &cutover.id])?;
    let peers = listed["peers"]["prerequisites"].as_array().unwrap();
    assert!(
        peers
            .iter()
            .any(|peer| peer["id"] == remote.id && peer["product_slug"] == other.slug),
        "{listed}"
    );
    for args in [["task", "depend", "list"], ["task", "show", "--with-primary-id"]] {
        let mut args = args.to_vec();
        args.push(&cutover.id);
        let human = run_boss_human(socket, &args)?;
        assert!(human.contains(&label), "{args:?}: {human}");
        assert!(human.contains("Remote cache"), "{args:?}: {human}");
    }
    // The far end sees the dependent qualified the same way.
    let human = run_boss_human(socket, &["chore", "show", &remote.id])?;
    assert!(human.contains(&qualified(&home, &cutover)), "{human}");

    let human = run_boss_human(socket, &["project", "deps", &project.id])?;
    assert!(human.contains(&format!("{label} \"Remote cache\"")), "{human}");

    for (verb, key) in [("chore", "chores"), ("task", "tasks")] {
        let args = [verb, "list", "--product", &home.slug, "--prerequisites-of", &cutover.id];
        let listing = run_boss(socket, &args)?;
        assert_eq!(row(&listing, key, &remote.id)["product_slug"], other.slug);
        let human = run_boss_human(socket, &args)?;
        assert!(human.contains(&other.slug), "{human}");
        assert!(human.contains("Remote cache"), "{human}");
    }
    let listing = run_boss(
        socket,
        &[
            "project",
            "list",
            "--product",
            &home.slug,
            "--prerequisites-of",
            &cutover.id,
        ],
    )?;
    assert_eq!(
        row(&listing, "projects", &remote_project.id)["product_slug"],
        other.slug
    );

    let listing = run_boss(
        socket,
        &["task", "list", "--product", &other.slug, "--dependents-of", &remote.id],
    )?;
    assert_eq!(row(&listing, "tasks", &cutover.id)["product_slug"], home.slug);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_the_flag_off_refuses_new_cross_product_edges_without_a_restart() -> Result<()> {
    let engine = TestEngine::spawn().await?;
    let socket = engine.socket_str();
    let mut client = BossClient::connect_socket(socket).await?;
    let home = create_product(&mut client, "Harbor").await?;
    let other = create_product(&mut client, "Lighthouse").await?;
    let dependent = create_chore(&mut client, &home.id, "Dependent").await?;
    let prerequisite = create_chore(&mut client, &other.id, "Prerequisite").await?;
    let add = ["task", "depend", "add", dependent.id.as_str(), prerequisite.id.as_str()];

    set_flag(&mut client, false).await?;
    let refusal = run_boss_expect_failure(socket, &add)?;
    assert!(refusal.contains("within a single product"), "{refusal}");

    set_flag(&mut client, true).await?;
    run_boss(socket, &add)?;
    Ok(())
}

async fn set_flag(client: &mut BossClient, enabled: bool) -> Result<()> {
    let request = FrontendRequest::SetFeatureFlag {
        name: "cross_product_dependencies".to_owned(),
        enabled,
        source: None,
    };
    match client.send_request(&request).await? {
        FrontendEvent::FeatureFlagSet { .. } => Ok(()),
        other => anyhow::bail!("unexpected response to SetFeatureFlag: {other:?}"),
    }
}
