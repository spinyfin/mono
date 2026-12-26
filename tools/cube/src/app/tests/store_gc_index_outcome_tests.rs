//! Index-cache trouble must not invalidate completed operation maintenance.
use super::store_gc_tests::*;
use super::support::{FakeRunner, audit_events, seed_mono_repo, with_database_path};
use crate::app::store_gc::{store_gc_attention, store_gc_due, store_gc_failures_key, store_gc_last_at_key};
use crate::cli::Cli;
use crate::lock::RepoLock;
use crate::store::Store;
use clap::Parser;
use std::fs;

#[test]
fn index_trouble_preserves_maintenance_outcome_and_daily_schedule() {
    let _env = super::support::ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    for deferred in [false, true] {
        let (tempdir, database_path) = with_database_path();
        seed_mono_repo(&tempdir.path().join("workspaces"), &database_path);
        let source = seed_store_files(&source_of(&database_path));
        let repo = source.join(".jj/repo");
        let stray = repo.join(cube_index_gc::QUARANTINE).join("stray");
        let _lock = if deferred {
            Some(RepoLock::acquire(&repo.join(cube_index_gc::LOCK)).unwrap())
        } else {
            fs::create_dir_all(stray.parent().unwrap()).unwrap();
            fs::write(&stray, "keep this recovery evidence").unwrap();
            let saved = repo
                .join(cube_index_gc::QUARANTINE)
                .join("operations")
                .join("e".repeat(128));
            fs::create_dir_all(saved.parent().unwrap()).unwrap();
            fs::write(&saved, "f".repeat(128)).unwrap();
            fs::remove_dir(repo.join("index/operations")).unwrap();
            None
        };
        let now = crate::app::util::current_epoch_s().unwrap();
        let mut expected = vec![
            op_log_command(&source, &format!("{} {}\n", "a".repeat(64), now)),
            fresh_index_command(&source),
            fresh_index_command(&source),
            ps_command(&source, ""),
            gc_index_command(&source, &["util", "gc", "--expire", "now"]),
            fresh_index_command(&source),
        ];
        // Recovery trouble or a held index lock returns before the quiet probe.
        expected.extend(pr_ref_commands(&source, "", ""));
        let runner = FakeRunner::new(expected);
        let result = run_host_quiet_gc(
            Cli::parse_from(["cube", "repo", "gc", "mono"]),
            Some(&database_path),
            &runner,
        )
        .expect("index recovery cannot prevent operation collection");
        runner.assert_exhausted();
        let report = &result.payload["store_gc"];
        assert_eq!(report["collection"], "immediate");
        if deferred {
            assert_eq!(report["index"]["deferred"], true);
        } else {
            assert!(report["index"]["unreadable"].as_u64().unwrap() > 0);
            assert_eq!(report["index"]["restored"], 1);
            assert!(repo.join("index/operations").join("e".repeat(128)).exists());
            assert!(stray.exists());
        }
        let store = Store::open_at(&database_path).unwrap();
        assert_eq!(
            store.get_pool_metadata_i(&store_gc_failures_key("mono")).unwrap(),
            Some(0)
        );
        let stamp = store
            .get_pool_metadata_i(&store_gc_last_at_key("mono"))
            .unwrap()
            .unwrap();
        assert!(stamp >= now);
        assert!(!store_gc_due(&store, "mono", now + 2 * 60 * 60));
        assert!(store_gc_due(&store, "mono", stamp + 25 * 60 * 60));
        let attention = store_gc_attention(&store, &["mono".into()]);
        assert_eq!(
            attention[0].last_outcome,
            crate::app::store_gc::StoreGcOutcome::Maintained
        );
        assert!(attention[0].summary().contains("maintained its operation store"));
        assert!(attention[0].summary().contains("Index cleanup:"));
        assert!(
            audit_events(&tempdir)
                .iter()
                .any(|e| e["event"] == "repo.store_gc" && e["index"] == report["index"])
        );
    }
}
