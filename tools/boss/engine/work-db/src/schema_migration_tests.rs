use super::super::{WorkDb, registry};
use super::*;

fn independent() -> [Migration; 2] {
    [
        Migration {
            id: "20261028_1200_alpha".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch("CREATE TABLE alpha (value TEXT); INSERT INTO trace VALUES ('alpha')")?;
                Ok(())
            },
        },
        Migration {
            id: "20261028_1201_beta".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch("CREATE TABLE beta (value TEXT); INSERT INTO trace VALUES ('beta')")?;
                Ok(())
            },
        },
    ]
}

fn trace(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT name FROM trace ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn independent_migrations_run_in_id_order_regardless_of_registry_order() {
    for reverse in [false, true] {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(CREATE_LEDGER).unwrap();
        conn.execute_batch("CREATE TABLE trace (name TEXT)").unwrap();
        let mut migrations = independent();
        if reverse {
            migrations.reverse();
        }
        for _ in 0..2 {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            apply(&tx, &migrations, None).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(trace(&conn), ["alpha", "beta"]);
        assert_eq!(applied(&conn).unwrap().len(), 2);
    }
}

#[test]
fn earlier_id_added_later_is_still_applied() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(CREATE_LEDGER).unwrap();
    conn.execute_batch("CREATE TABLE trace (name TEXT)").unwrap();
    let migrations = independent();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    apply(&tx, &migrations[1..], None).unwrap();
    tx.commit().unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    apply(&tx, &migrations, None).unwrap();
    tx.commit().unwrap();
    assert_eq!(trace(&conn), ["beta", "alpha"]);
}

#[test]
fn bootstrap_last_integer_version_never_replays_legacy_migrations() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT); INSERT INTO metadata VALUES ('schema_version', '60')")
        .unwrap();
    let mut known: Vec<_> = registry::all()
        .into_iter()
        .filter(|m| m.legacy_version.is_some())
        .collect();
    for migration in &mut known {
        migration.apply = |_| panic!("an applied legacy migration was replayed");
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    apply(&tx, &known, Some(60)).unwrap();
    tx.commit().unwrap();
    assert_eq!(applied(&conn).unwrap(), known.iter().map(|m| m.id.clone()).collect());
    let before: Vec<(String, String)> = conn
        .prepare("SELECT id, applied_at FROM schema_migrations ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    apply(&tx, &known, None).unwrap();
    tx.commit().unwrap();
    let after: Vec<(String, String)> = conn
        .prepare("SELECT id, applied_at FROM schema_migrations ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(before, after);
}

#[test]
fn unknown_id_refuses_engine_startup_before_applying_pending_migrations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("future.db");
    let db = WorkDb::open(path.clone()).unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        "INSERT INTO schema_migrations VALUES ('20990101_0000_future', 'future');
         DELETE FROM schema_migrations WHERE id = '00000000_0000_v035_restore_reports';
         DROP TABLE execution_restore_reports;",
    )
    .unwrap();
    let before = applied(&conn).unwrap();
    drop(conn);
    drop(db);
    let error = WorkDb::open(path.clone())
        .err()
        .expect("unknown migration must reject startup");
    let message = format!("{error:#}");
    assert!(
        message.contains("20990101_0000_future") && message.contains("newer"),
        "{message}"
    );
    let conn = Connection::open(path).unwrap();
    assert_eq!(applied(&conn).unwrap(), before);
    assert!(!super::super::table_exists(&conn, "execution_restore_reports").unwrap());
}

#[test]
fn unknown_integer_version_is_rejected_without_bootstrap() {
    let db = WorkDb::open_in_memory().unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch("DROP TABLE schema_migrations; INSERT INTO metadata VALUES ('schema_version', '61')")
        .unwrap();
    drop(conn);
    let error = db.init().unwrap_err();
    assert!(format!("{error:#}").contains("newer"));
    let conn = db.connect().unwrap();
    assert!(!super::super::table_exists(&conn, "schema_migrations").unwrap());
    let version: String = conn
        .query_row("SELECT value FROM metadata WHERE key = 'schema_version'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(version, "61");
}

#[test]
fn failed_migration_rolls_back_schema_data_and_ledger_including_bootstrap() {
    for bootstrap in [false, true] {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT); INSERT INTO metadata VALUES ('schema_version', '0'); CREATE TABLE trace (name TEXT)").unwrap();
        if !bootstrap {
            conn.execute_batch(CREATE_LEDGER).unwrap();
        }
        let mut known = independent().into_iter().collect::<Vec<_>>();
        known.push(Migration {
            id: "20261028_1202_failure".into(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch("INSERT INTO trace VALUES ('failure'); CREATE TABLE partial (id INTEGER)")?;
                anyhow::bail!("intentional migration failure")
            },
        });
        {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            let error = apply(&tx, &known, bootstrap.then_some(0)).unwrap_err();
            assert!(format!("{error:#}").contains("20261028_1202_failure"));
        }
        assert!(trace(&conn).is_empty());
        for table in ["alpha", "beta", "partial"] {
            assert!(!super::super::table_exists(&conn, table).unwrap());
        }
        if bootstrap {
            assert!(!super::super::table_exists(&conn, "schema_migrations").unwrap());
            let version: String = conn
                .query_row("SELECT value FROM metadata WHERE key = 'schema_version'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(version, "0");
        } else {
            assert!(applied(&conn).unwrap().is_empty());
        }
    }
}

#[test]
fn duplicate_ids_are_rejected_before_any_changes() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(CREATE_LEDGER).unwrap();
    conn.execute_batch("CREATE TABLE trace (name TEXT)").unwrap();
    let mut known = independent();
    known[1].id = known[0].id.clone();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    assert!(apply(&tx, &known, None).unwrap_err().to_string().contains("duplicate"));
    assert!(trace(&tx).is_empty());
    assert!(applied(&tx).unwrap().is_empty());
}

#[test]
fn historical_ids_preserve_integer_order() {
    let mut known = registry::all();
    known.sort_by(|a, b| a.id.cmp(&b.id));
    let versions: Vec<_> = known.iter().filter_map(|m| m.legacy_version).collect();
    assert_eq!(versions, (1..=60).collect::<Vec<_>>());
}

#[test]
fn malformed_or_legacy_prefixed_named_ids_are_rejected_before_any_changes() {
    for bad_id in [
        "00000000_0000_v061_new_integer",
        "20261209_missing_time",
        "20251209_1200_before_epoch",
        "20261309_1200_bad_month",
        "20261232_1200_bad_day",
        "20261209_2400_bad_hour",
        "20261209_1260_bad_minute",
        "20261209_1200_",
        "20261209_1200_UpperCase",
        "20261209_1200_9leading_digit",
        "20261209_1200_trailing_",
        "20261209_1200_double__underscore",
        "20261209_1200_with-hyphen",
    ] {
        assert!(
            validate_named_migration_id(bad_id).is_err(),
            "expected invalid migration id {bad_id:?} to be rejected"
        );
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(CREATE_LEDGER).unwrap();
        conn.execute_batch("CREATE TABLE trace (name TEXT)").unwrap();
        let bad = [Migration {
            id: bad_id.to_owned(),
            legacy_version: None,
            apply: |conn| {
                conn.execute_batch("INSERT INTO trace VALUES ('ran')")?;
                Ok(())
            },
        }];
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert!(apply(&tx, &bad, None).is_err(), "apply must reject {bad_id:?}");
        assert!(trace(&tx).is_empty(), "rejected migration {bad_id:?} must not run");
        assert!(applied(&tx).unwrap().is_empty());
    }
}

/// Proves build-generated discovery did not drop any `src/migrations/*.rs`
/// module and that every module's stem matches its `MigrationSpec.id`.
#[test]
fn collected_migration_count_equals_migration_modules_on_disk() {
    registry::validate_module_migrations().expect("all generated migration modules must validate");

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set when a test runs");
    let migrations_dir = std::path::Path::new(&manifest_dir).join("src/migrations");
    let mut disk_stems: Vec<String> = std::fs::read_dir(&migrations_dir)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", migrations_dir.display()))
        .map(|entry| entry.expect("read src/migrations entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .map(|path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .expect("utf-8 migration file stem")
                .to_owned()
        })
        .collect();
    disk_stems.sort();

    assert!(
        !disk_stems.is_empty(),
        "expected per-file migration modules under src/migrations/"
    );
    assert_eq!(
        registry::module_count(),
        disk_stems.len(),
        "compiled MODULE_COUNT disagrees with src/migrations/*.rs count on disk"
    );
    let collected = registry::module_migrations();
    assert_eq!(
        collected.len(),
        disk_stems.len(),
        "collected MODULE_MIGRATIONS slice length disagrees with src/migrations/*.rs files on disk"
    );
    let collected_stems: Vec<String> = collected.iter().map(|(stem, _)| (*stem).to_owned()).collect();
    let collected_ids: Vec<String> = collected.iter().map(|(_, spec)| spec.id.to_owned()).collect();
    assert_eq!(collected_stems, disk_stems);
    assert_eq!(collected_ids, disk_stems);

    let all = registry::all();
    let frozen = registry::frozen_historical();
    assert_eq!(
        all.len(),
        frozen.len() + disk_stems.len(),
        "registry::all() must contain every frozen historical migration plus every src/migrations/*.rs module"
    );
    let unique: std::collections::BTreeSet<_> = all.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        unique.len(),
        all.len(),
        "duplicate migration id across frozen_historical() and src/migrations/*.rs"
    );
}

/// Seals `frozen_historical()` in `schema_migration_registry.rs` so it can never
/// be used as an append point for new migrations.
#[test]
fn frozen_historical_registry_is_closed() {
    use sha2::{Digest, Sha256};

    const FROZEN_HISTORICAL_COUNT: usize = 190;
    const FROZEN_HISTORICAL_MAX_NAMED_ID: &str = "20261209_0430_followup_materializations";
    const FROZEN_HISTORICAL_SHA256: &str = "8789e2a8dac9456aef8a59b4527f0cac5d035642e52c0509eb994d7c1b53c868";

    let frozen = registry::frozen_historical();
    for entry in &frozen {
        if entry.legacy_version.is_none() {
            assert!(
                entry.id.as_str() <= FROZEN_HISTORICAL_MAX_NAMED_ID,
                "post-cutover migration {:?} was added to frozen_historical() in schema_migration_registry.rs; \
                 create tools/boss/engine/work-db/src/migrations/{}.rs instead",
                entry.id,
                entry.id
            );
        }
    }
    assert_eq!(
        frozen.len(),
        FROZEN_HISTORICAL_COUNT,
        "frozen_historical() in schema_migration_registry.rs is closed to new entries. \
         Add new migrations as standalone files under tools/boss/engine/work-db/src/migrations/<YYYYMMDD_HHMM_name>.rs. \
         (If extracting a pre-cutover entry out of frozen_historical() into src/migrations/, update \
         FROZEN_HISTORICAL_COUNT and FROZEN_HISTORICAL_SHA256 together.)"
    );
    let mut ids: Vec<String> = frozen.into_iter().map(|m| m.id).collect();
    ids.sort();
    let mut hasher = Sha256::new();
    hasher.update(ids.join("\n").as_bytes());
    let actual_sha256 = format!("{:x}", hasher.finalize());
    assert_eq!(
        actual_sha256, FROZEN_HISTORICAL_SHA256,
        "frozen_historical() ids changed; do not add or edit entries in schema_migration_registry.rs"
    );
}

fn collect_non_test_rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if name == "tests" || name == "test_support" {
                continue;
            }
            collect_non_test_rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs")
            && !name.ends_with("_tests.rs")
            && !name.starts_with("test_support")
            && name != "test_db_template.rs"
        {
            out.push(path);
        }
    }
}

/// Catches a `MIGRATION_ID = "20YYMMDD_HHMM_..."` constant authored in a domain
/// module whose author forgot to add the corresponding `src/migrations/<id>.rs`.
#[test]
fn every_declared_migration_id_in_source_is_registered() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set when a test runs");
    let src_dir = std::path::Path::new(&manifest_dir).join("src");
    let mut files = Vec::new();
    collect_non_test_rust_files(&src_dir, &mut files);
    files.sort();

    let registered: std::collections::BTreeSet<String> = registry::all().into_iter().map(|m| m.id).collect();
    let literal_re = regex::Regex::new(r#""(20\d{6}_\d{4}_[a-z0-9_]+)""#).unwrap();
    let mut unregistered = Vec::new();

    for file in files {
        let contents = std::fs::read_to_string(&file).unwrap();
        let production_head = contents.split("\n#[cfg(test)]\nmod ").next().unwrap_or(&contents);
        for captures in literal_re.captures_iter(production_head) {
            let candidate = &captures[1];
            if validate_named_migration_id(candidate).is_ok() && !registered.contains(candidate) {
                let rel = file.strip_prefix(&manifest_dir).unwrap_or(&file);
                unregistered.push(format!("{}: {candidate}", rel.display()));
            }
        }
    }

    assert!(
        unregistered.is_empty(),
        "found migration id literal(s) in work-db/src not registered via src/migrations/<id>.rs: {unregistered:?}"
    );
}
