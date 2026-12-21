//! Provider credits are a usage unit of their own: unknown until recorded,
//! stored beside the token classes without touching them, replaced by
//! identity (never by comparing amounts) and never converted.

use super::*;

use boss_engine_storage_values::RunCostSnapshot;
use boss_engine_storage_values::provider_credits::{
    ProviderCreditAmount, ProviderCreditBasis, ProviderCreditPortion, ProviderCreditRecord, ProviderCreditSource,
    ProviderCreditUnit, RunProviderCredits,
};
use rusqlite::types::Value;

const TOKEN_COLUMNS: &str = "input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
    cache_creation_5m_tokens, cache_creation_1h_tokens, first_call_context_tokens,
    first_call_cache_write_tokens, peak_context_tokens, compactions, rounds, tool_calls_json";

fn running_execution(label: &str) -> (WorkDb, String, String) {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("provider-credits")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), label);
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    let (_, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            "/tmp/mono-agent-001",
        )
        .unwrap();
    (db, execution.id, run.id)
}

fn main_amount(value: f64, source: ProviderCreditSource) -> ProviderCreditAmount {
    ProviderCreditAmount {
        portion: ProviderCreditPortion::Main,
        amount: value,
        source,
    }
}

fn record(session: &str, turn: Option<&str>, amounts: Vec<ProviderCreditAmount>) -> ProviderCreditRecord {
    ProviderCreditRecord {
        unit: ProviderCreditUnit::KiroCredit,
        session_id: session.into(),
        turn_id: turn.map(str::to_owned),
        cli_version: Some("3.8.1".into()),
        amounts,
    }
}

fn turn(session: &str, turn_id: &str, value: f64) -> ProviderCreditRecord {
    record(
        session,
        Some(turn_id),
        vec![main_amount(value, ProviderCreditSource::TurnCompletion)],
    )
}

fn cumulative(session: &str, value: f64) -> ProviderCreditRecord {
    record(
        session,
        None,
        vec![main_amount(value, ProviderCreditSource::SessionUsage)],
    )
}

type Headline = (Option<f64>, Option<String>, Option<String>);
type UpgradedRow = (String, Option<i64>, Option<f64>, Option<String>, Option<String>);

fn headline(db: &WorkDb, run_id: &str) -> Headline {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT provider_credits, provider_credit_unit, provider_credit_provenance FROM work_runs WHERE id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn token_columns(db: &WorkDb, run_id: &str) -> Vec<Value> {
    db.connect()
        .unwrap()
        .query_row(
            &format!("SELECT {TOKEN_COLUMNS} FROM work_runs WHERE id = ?1"),
            [run_id],
            |row| (0..12).map(|i| row.get::<_, Value>(i)).collect(),
        )
        .unwrap()
}

fn row_count(db: &WorkDb, run_id: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM run_provider_credits WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn a_run_with_no_credits_has_unknown_credits_rather_than_zero() {
    let (db, _, run_id) = running_execution("unknown credits");
    assert_eq!(db.run_provider_credits(&run_id).unwrap(), None);
    assert_eq!(headline(&db, &run_id), (None, None, None));
    assert_eq!(row_count(&db, &run_id), 0);
}

#[test]
fn a_credit_only_run_leaves_every_token_class_unknown() {
    let (db, execution_id, run_id) = running_execution("credit only");
    let before = token_columns(&db, &run_id);
    assert!(
        before.iter().all(|v| *v == Value::Null),
        "a new run has no token figures"
    );

    assert!(
        db.record_provider_credits(&execution_id, &turn("session-a", "turn-1", 0.05240020187396351))
            .unwrap()
    );

    assert_eq!(
        token_columns(&db, &run_id),
        before,
        "credits must not write a token column"
    );
    assert_eq!(
        headline(&db, &run_id),
        (
            Some(0.05240020187396351),
            Some("kiro_credit".into()),
            Some("turn_sum".into())
        )
    );
}

#[test]
fn a_token_snapshot_and_credits_do_not_disturb_each_other() {
    let (db, execution_id, run_id) = running_execution("both writers");
    db.set_run_cost_snapshot(
        &execution_id,
        RunCostSnapshot {
            input_tokens: Some(1_200),
            output_tokens: Some(300),
            cache_read_tokens: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    let tokens = token_columns(&db, &run_id);
    db.record_provider_credits(&execution_id, &cumulative("session-a", 0.5))
        .unwrap();
    assert_eq!(token_columns(&db, &run_id), tokens, "credits leave token figures alone");

    db.set_run_cost_snapshot(
        &execution_id,
        RunCostSnapshot {
            output_tokens: Some(450),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        headline(&db, &run_id),
        (Some(0.5), Some("kiro_credit".into()), Some("session_cumulative".into())),
        "a token snapshot leaves credits alone"
    );
    // A recorded zero stays a zero and is distinct from unknown.
    assert_eq!(token_columns(&db, &run_id)[3], Value::Integer(0));
}

#[test]
fn replaying_a_record_is_idempotent_and_never_compares_amounts() {
    let (db, execution_id, run_id) = running_execution("replay");
    let first = turn("session-a", "turn-2", 0.012415055621890544);
    for _ in 0..3 {
        db.record_provider_credits(&execution_id, &first).unwrap();
    }
    assert_eq!(row_count(&db, &run_id), 1);

    // The native transcript spells the same charge with a different last digit.
    // Identity is the session and turn, so this replaces the row instead of
    // adding a second one.
    let respelled = turn("session-a", "turn-2", 0.012415055621890545);
    db.record_provider_credits(&execution_id, &respelled).unwrap();
    assert_eq!(row_count(&db, &run_id), 1);
    let credits = db.run_provider_credits(&run_id).unwrap().unwrap();
    assert_eq!(credits.main, Some(0.012415055621890545));
}

#[test]
fn a_cumulative_value_replaces_instead_of_adding() {
    let (db, execution_id, run_id) = running_execution("cumulative");
    for total in [0.05240020187396351, 0.06481525749585405, 0.0891193294527363] {
        db.record_provider_credits(&execution_id, &cumulative("session-a", total))
            .unwrap();
    }
    assert_eq!(row_count(&db, &run_id), 1);
    assert_eq!(headline(&db, &run_id).0, Some(0.0891193294527363));

    // A later report that is lower still replaces: the provider's latest word wins.
    db.record_provider_credits(&execution_id, &cumulative("session-a", 0.07))
        .unwrap();
    assert_eq!(headline(&db, &run_id).0, Some(0.07));
}

#[test]
fn a_cumulative_figure_supersedes_the_turns_it_covers_but_turns_alone_are_summed() {
    let (db, execution_id, run_id) = running_execution("turns and cumulative");
    db.record_provider_credits(&execution_id, &turn("session-a", "turn-1", 0.25))
        .unwrap();
    db.record_provider_credits(&execution_id, &turn("session-a", "turn-2", 0.5))
        .unwrap();
    assert_eq!(
        headline(&db, &run_id),
        (Some(0.75), Some("kiro_credit".into()), Some("turn_sum".into()))
    );

    db.record_provider_credits(&execution_id, &cumulative("session-a", 1.0))
        .unwrap();
    assert_eq!(
        headline(&db, &run_id),
        (Some(1.0), Some("kiro_credit".into()), Some("session_cumulative".into())),
        "the cumulative figure describes the same charge as the turns, so it is not added to them"
    );

    // A second session is a distinct charge and adds; its basis differs.
    db.record_provider_credits(&execution_id, &turn("session-b", "turn-1", 0.5))
        .unwrap();
    assert_eq!(
        headline(&db, &run_id),
        (Some(1.5), Some("kiro_credit".into()), Some("mixed".into()))
    );
}

#[test]
fn portions_stay_apart_with_their_source_and_only_main_is_the_headline() {
    let (db, execution_id, run_id) = running_execution("portions");
    db.record_provider_credits(
        &execution_id,
        &record(
            "session-a",
            None,
            vec![
                main_amount(0.0891193294527363, ProviderCreditSource::CreditSplit),
                ProviderCreditAmount {
                    portion: ProviderCreditPortion::Auxiliary,
                    amount: 0.0058450264013267,
                    source: ProviderCreditSource::CreditSplit,
                },
                ProviderCreditAmount {
                    portion: ProviderCreditPortion::Delegated,
                    amount: 0.0,
                    source: ProviderCreditSource::CreditSplit,
                },
            ],
        ),
    )
    .unwrap();

    let credits = db.run_provider_credits(&run_id).unwrap().unwrap();
    assert_eq!(
        credits,
        RunProviderCredits {
            unit: ProviderCreditUnit::KiroCredit,
            main: Some(0.0891193294527363),
            auxiliary: Some(0.0058450264013267),
            delegated: Some(0.0),
            basis: Some(ProviderCreditBasis::SessionCumulative),
        }
    );
    assert_eq!(
        headline(&db, &run_id).0,
        Some(0.0891193294527363),
        "auxiliary is not folded in"
    );

    let rows = db.provider_credit_rows(&run_id).unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.turn_id.is_none()
        && row.entry.source == ProviderCreditSource::CreditSplit
        && row.cli_version.as_deref() == Some("3.8.1")
        && row.unit == ProviderCreditUnit::KiroCredit));

    // A portion that was never recorded is unknown, not zero.
    let (db, execution_id, run_id) = running_execution("main only");
    db.record_provider_credits(&execution_id, &cumulative("session-a", 1.0))
        .unwrap();
    let credits = db.run_provider_credits(&run_id).unwrap().unwrap();
    assert_eq!((credits.auxiliary, credits.delegated), (None, None));
}

#[test]
fn an_auxiliary_only_run_has_no_headline_amount() {
    let (db, execution_id, run_id) = running_execution("auxiliary only");
    db.record_provider_credits(
        &execution_id,
        &record(
            "session-a",
            None,
            vec![ProviderCreditAmount {
                portion: ProviderCreditPortion::Auxiliary,
                amount: 0.1,
                source: ProviderCreditSource::CreditSplit,
            }],
        ),
    )
    .unwrap();
    assert_eq!(headline(&db, &run_id), (None, None, None));
    assert_eq!(db.run_provider_credits(&run_id).unwrap().unwrap().auxiliary, Some(0.1));
}

#[test]
fn an_execution_without_a_run_row_and_an_unusable_record_write_nothing() {
    let (db, execution_id, run_id) = running_execution("rejected");
    let written = db
        .record_provider_credits("exec-missing", &turn("session-a", "turn-1", 1.0))
        .unwrap();
    assert!(!written, "no run row means nothing is written");
    for bad in [
        turn("session-a", "turn-1", f64::NAN),
        turn("session-a", "turn-1", -1.0),
        turn("", "turn-1", 1.0),
        turn("session-a", "", 1.0),
        record("session-a", None, vec![]),
    ] {
        assert!(db.record_provider_credits(&execution_id, &bad).is_err());
    }
    assert_eq!(row_count(&db, &run_id), 0);
    assert_eq!(headline(&db, &run_id), (None, None, None));
}

#[test]
fn a_run_never_mixes_units() {
    let (db, execution_id, run_id) = running_execution("units");
    db.record_provider_credits(&execution_id, &cumulative("session-a", 1.0))
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE run_provider_credits SET unit = 'other_unit' WHERE run_id = ?1",
            [&run_id],
        )
        .unwrap();
    let error = db
        .record_provider_credits(&execution_id, &cumulative("session-b", 2.0))
        .unwrap_err()
        .to_string();
    assert!(error.contains("refusing to mix"), "{error}");
    assert_eq!(row_count(&db, &run_id), 1);
}

#[test]
fn existing_drivers_rows_are_unchanged_by_another_runs_credits() {
    let (db, execution_id, run_id) = running_execution("token driver");
    db.set_run_cost_snapshot(
        &execution_id,
        RunCostSnapshot {
            model: Some("claude-sonnet-5-5".into()),
            input_tokens: Some(10),
            output_tokens: Some(20),
            cache_creation_tokens: Some(30),
            cache_read_tokens: Some(40),
            rounds: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let snapshot = |db: &WorkDb| -> Vec<Value> {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, rounds,
                        usage_unavailable, provider_credits, provider_credit_unit, provider_credit_provenance
                 FROM work_runs WHERE id = ?1",
                [&run_id],
                |row| (0..10).map(|i| row.get::<_, Value>(i)).collect(),
            )
            .unwrap()
    };
    let before = snapshot(&db);
    assert_eq!(&before[7..], &[Value::Null, Value::Null, Value::Null]);

    let product = db.list_products().unwrap().remove(0);
    let chore = create_test_chore(&db, product.id.clone(), "credit driver");
    let other = create_ready_chore_execution(&db, chore.id.clone());
    db.start_execution_run(
        &other.id,
        "worker-2",
        "mono",
        "lease-2",
        "mono-agent-002",
        "/tmp/mono-agent-002",
    )
    .unwrap();
    db.record_provider_credits(&other.id, &cumulative("session-z", 3.0))
        .unwrap();

    assert_eq!(snapshot(&db), before);
    assert_eq!(db.run_provider_credits(&run_id).unwrap(), None);
}

#[test]
fn credits_go_with_their_run() {
    let (db, execution_id, run_id) = running_execution("cascade");
    db.record_provider_credits(&execution_id, &cumulative("session-a", 1.0))
        .unwrap();
    db.connect()
        .unwrap()
        .execute("DELETE FROM work_runs WHERE id = ?1", [&run_id])
        .unwrap();
    assert_eq!(row_count(&db, &run_id), 0);
}

#[test]
fn upgrading_a_database_that_predates_credits_keeps_existing_runs_with_unknown_credits() {
    let (_dir, path) = disk_db_path("provider-credits-upgrade");
    let run_id;
    {
        let (db, execution_id, id) = {
            let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
            let product = create_test_product(&db);
            let chore = create_test_chore(&db, product.id.clone(), "predates credits");
            let execution = create_ready_chore_execution(&db, chore.id.clone());
            let (_, run) = db
                .start_execution_run(&execution.id, "worker-1", "mono", "lease-1", "mono-agent-001", "/tmp/a")
                .unwrap();
            (db, execution.id, run.id)
        };
        run_id = id;
        db.set_run_cost_snapshot(
            &execution_id,
            RunCostSnapshot {
                input_tokens: Some(7),
                output_tokens: Some(8),
                ..Default::default()
            },
        )
        .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "DROP TABLE run_provider_credits;
                 ALTER TABLE work_runs DROP COLUMN provider_credits;
                 ALTER TABLE work_runs DROP COLUMN provider_credit_unit;
                 ALTER TABLE work_runs DROP COLUMN provider_credit_provenance;",
            )
            .unwrap();
            conn.execute(
                "DELETE FROM schema_migrations WHERE id = ?1",
                [crate::schema_provider_credits::MIGRATION_ID],
            )
            .unwrap();
        }
    }
    for _ in 0..2 {
        let db = crate::test_support::open_with_cached_schema(path.clone()).unwrap();
        {
            let conn = db.connect().unwrap();
            let applied: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_migrations WHERE id = ?1",
                    [crate::schema_provider_credits::MIGRATION_ID],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(applied, 1);
            let (input, output): (Option<i64>, Option<i64>) = conn
                .query_row(
                    "SELECT input_tokens, output_tokens FROM work_runs WHERE id = ?1",
                    [&run_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!((input, output), (Some(7), Some(8)));
        }
        assert_eq!(headline(&db, &run_id), (None, None, None));
        assert_eq!(db.run_provider_credits(&run_id).unwrap(), None);
    }
}

#[test]
fn the_migration_is_idempotent_on_a_partly_applied_schema() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE work_runs (id TEXT PRIMARY KEY, input_tokens INTEGER, provider_credits REAL);
         INSERT INTO work_runs (id, input_tokens) VALUES ('old', 0), ('older', NULL);",
    )
    .unwrap();
    for _ in 0..2 {
        crate::schema_provider_credits::migrate(&conn).unwrap();
    }
    let rows: Vec<UpgradedRow> = conn
        .prepare(
            "SELECT id, input_tokens, provider_credits, provider_credit_unit, provider_credit_provenance
             FROM work_runs ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            ("old".into(), Some(0), None, None, None),
            ("older".into(), None, None, None, None),
        ]
    );
}
