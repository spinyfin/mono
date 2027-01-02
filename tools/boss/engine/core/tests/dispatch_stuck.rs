//! End-to-end CLI tests for `bossctl dispatch stuck --since` against a live
//! in-process engine backed by a real SQLite `WorkDb`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use boss_client::wait_for_socket;
use boss_engine::app::{ServeOverrides, serve_with_overrides};
use boss_engine::config::WorkConfig;
use boss_engine::work::WorkDb;
use boss_protocol::{CreateChoreInput, CreateProductInput};
use boss_work_db_fixtures::WorkDbFixtures;

struct LiveEngine {
    socket_path: std::path::PathBuf,
    db_path: std::path::PathBuf,
    _temp: tempfile::TempDir,
    join: tokio::task::JoinHandle<Result<()>>,
}

impl LiveEngine {
    async fn spawn() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let socket_path = temp.path().join("engine.sock");
        let db_path = temp.path().join("state.db");
        let work_config = WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(db_path.clone())
            .build();
        let cfg = Arc::new(boss_engine_test_isolation::runtime_config(work_config, None));
        let socket_for_serve = socket_path.clone();
        let join = tokio::spawn(async move {
            serve_with_overrides(cfg, socket_for_serve, None, None, None, None, ServeOverrides::default()).await
        });
        if !wait_for_socket(socket_path.to_str().unwrap(), Duration::from_secs(30)).await {
            return Err(anyhow!("engine never bound socket {}", socket_path.display()));
        }
        Ok(Self {
            socket_path,
            db_path,
            _temp: temp,
            join,
        })
    }

    fn socket_str(&self) -> &str {
        self.socket_path.to_str().unwrap()
    }

    fn db(&self) -> Result<WorkDb> {
        WorkDb::open(self.db_path.clone())
    }
}

impl Drop for LiveEngine {
    fn drop(&mut self) {
        self.join.abort();
    }
}

async fn run_bossctl(socket: &str, extra: &[&str]) -> std::process::Output {
    let mut cmd = tokio::process::Command::new(std::env::var("BOSSCTL_TEST_BINARY").unwrap());
    cmd.args(["--socket-path", socket, "--json"]);
    cmd.args(extra);
    cmd.env("BOSS_ENGINE_AUTOSTART", "0");
    cmd.kill_on_drop(true);
    cmd.output().await.expect("spawn bossctl")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_stuck_since_excludes_items_stuck_or_parked_before_cutoff() -> Result<()> {
    let engine = LiveEngine::spawn().await?;
    let db = engine.db()?;
    let product = db.create_product(
        CreateProductInput::builder()
            .name("StuckRecency")
            .repo_remote_url("git@example.com:example/repo.git")
            .build(),
    )?;

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let old_parked = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Parked for three weeks")
            .autostart(false)
            .build(),
    )?;
    db.park_work_item_as_actor(&old_parked.id, true, Some("deferred"), "human")?;

    let old_stuck = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Stuck three days ago")
            .autostart(false)
            .build(),
    )?;
    let recent_stuck = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Stuck two hours ago")
            .autostart(false)
            .build(),
    )?;

    let conn = db.connect()?;
    conn.execute(
        "UPDATE tasks SET parked_at = ?2 WHERE id = ?1",
        [&old_parked.id, &(now - 21 * 86_400).to_string()],
    )?;
    conn.execute(
        "UPDATE task_status_audit SET changed_at = ?2 WHERE work_item_id = ?1",
        [&old_stuck.id, &(now - 3 * 86_400).to_string()],
    )?;
    conn.execute(
        "UPDATE task_status_audit SET changed_at = ?2 WHERE work_item_id = ?1",
        [&recent_stuck.id, &(now - 2 * 3_600).to_string()],
    )?;
    drop(conn);

    // Without `--since` or `--min-age`, a 7-day minimum age applies (keeping
    // the 21-day parked item and excluding the 3-day and 2-hour stuck items)
    // and question_since_epoch_s reflects the 7-day window.
    let bare_out = run_bossctl(engine.socket_str(), &["dispatch", "stuck"]).await;
    assert!(
        bare_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bare_out.stderr)
    );
    let bare_json: serde_json::Value = serde_json::from_slice(&bare_out.stdout)?;
    assert_eq!(bare_json["minimum_age_secs"].as_i64(), Some(7 * 86_400));
    let generated_at = bare_json["generated_at_epoch_s"].as_i64().unwrap();
    let question_since = bare_json["question_since_epoch_s"].as_i64().unwrap();
    assert_eq!(generated_at - question_since, 7 * 86_400);
    let bare_ids: Vec<&str> = bare_json["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["work_item_id"].as_str().unwrap())
        .collect();
    assert!(bare_ids.contains(&old_parked.id.as_str()), "{bare_ids:?}");
    assert!(!bare_ids.contains(&old_stuck.id.as_str()), "{bare_ids:?}");
    assert!(!bare_ids.contains(&recent_stuck.id.as_str()), "{bare_ids:?}");

    // `--min-age 0s` removes the 7-day floor and returns all three items.
    let all_out = run_bossctl(engine.socket_str(), &["dispatch", "stuck", "--min-age", "0s"]).await;
    assert!(
        all_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&all_out.stderr)
    );
    let all_json: serde_json::Value = serde_json::from_slice(&all_out.stdout)?;
    assert_eq!(all_json["minimum_age_secs"].as_i64(), Some(0));
    let all_ids: Vec<&str> = all_json["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["work_item_id"].as_str().unwrap())
        .collect();
    assert!(all_ids.contains(&old_parked.id.as_str()), "{all_ids:?}");
    assert!(all_ids.contains(&old_stuck.id.as_str()), "{all_ids:?}");
    assert!(all_ids.contains(&recent_stuck.id.as_str()), "{all_ids:?}");

    // `--since 1d` excludes the weeks-old parked item and the 3-day-old stuck item,
    // and keeps the item that went stuck 2 hours ago.
    let recent_out = run_bossctl(engine.socket_str(), &["dispatch", "stuck", "--since", "1d"]).await;
    assert!(
        recent_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&recent_out.stderr)
    );
    let recent_json: serde_json::Value = serde_json::from_slice(&recent_out.stdout)?;
    let recent_ids: Vec<&str> = recent_json["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["work_item_id"].as_str().unwrap())
        .collect();
    assert!(
        !recent_ids.contains(&old_parked.id.as_str()),
        "weeks-old parked item must be excluded by --since 1d: {recent_ids:?}"
    );
    assert!(
        !recent_ids.contains(&old_stuck.id.as_str()),
        "3-day-old stuck item must be excluded by --since 1d: {recent_ids:?}"
    );
    assert!(
        recent_ids.contains(&recent_stuck.id.as_str()),
        "2-hour-old stuck item must be included by --since 1d: {recent_ids:?}"
    );
    assert!(recent_json["since_epoch_s"].as_i64().is_some());

    // Absolute epoch cutoff at exact `recent_stuck` timestamp includes it; cutoff + 1 excludes it.
    let recent_ts = now - 2 * 3_600;
    let at_boundary = run_bossctl(
        engine.socket_str(),
        &["dispatch", "stuck", "--since", &recent_ts.to_string()],
    )
    .await;
    assert!(at_boundary.status.success());
    let at_boundary_json: serde_json::Value = serde_json::from_slice(&at_boundary.stdout)?;
    assert_eq!(at_boundary_json["rows"].as_array().unwrap().len(), 1);
    assert_eq!(at_boundary_json["rows"][0]["work_item_id"], recent_stuck.id);

    let after_boundary = run_bossctl(
        engine.socket_str(),
        &["dispatch", "stuck", "--since", &(recent_ts + 1).to_string()],
    )
    .await;
    assert!(after_boundary.status.success());
    let after_boundary_json: serde_json::Value = serde_json::from_slice(&after_boundary.stdout)?;
    assert!(after_boundary_json["rows"].as_array().unwrap().is_empty());

    // `--help` documents the recency semantics truthfully.
    let help = tokio::process::Command::new(std::env::var("BOSSCTL_TEST_BINARY").unwrap())
        .args(["dispatch", "stuck", "--help"])
        .output()
        .await?;
    assert!(help.status.success());
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_text.contains("entered their current stuck or parked state"),
        "help must explain --since recency semantics:\n{help_text}"
    );
    assert!(
        help_text.contains("--min-age"),
        "help must document --min-age:\n{help_text}"
    );
    Ok(())
}
