use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boss_engine_callback_registry::{
    CallbackKind, CallbackOutcome, CallbackRegistry, FixtureDriver, RegistrationId, RegistrationSpec, Schedule,
    SchedulingMode, StatementCoverage, observe_statement,
};

#[test]
fn fixture_scheduling_mode_is_opt_in() {
    assert_eq!(CallbackRegistry::new().scheduling_mode(), SchedulingMode::Automatic);
    assert_eq!(
        CallbackRegistry::for_fixtures().scheduling_mode(),
        SchedulingMode::Fixture
    );
}

#[test]
fn a_new_registration_is_enumerated_without_a_second_list() {
    let registry = CallbackRegistry::new();
    let registration = registry.register_fn(
        RegistrationSpec::new("new_sweep", CallbackKind::Sweep, Schedule::Manual),
        |_request| async { CallbackOutcome::completed() },
    );

    let registrations = registry.registrations();
    assert_eq!(registrations.len(), 1);
    assert_eq!(registrations[0].id(), registration.id());
    assert_eq!(registrations[0].metadata().name, "new_sweep");
}

#[tokio::test(start_paused = true)]
async fn fixture_driver_invokes_callbacks_without_wall_clock_sleep() {
    let registry = CallbackRegistry::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = Arc::clone(&calls);
    registry.register_fn(
        RegistrationSpec::new(
            "deterministic",
            CallbackKind::Sweep,
            Schedule::fixed(std::time::Duration::from_secs(3600)),
        ),
        move |_request| {
            let calls = Arc::clone(&callback_calls);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                CallbackOutcome::active()
            }
        },
    );
    let coverage = Arc::new(StatementCoverage::new());
    let driver = FixtureDriver::new(registry, coverage);

    let before = tokio::time::Instant::now();
    let completions = driver.invoke_all().await;
    let after = tokio::time::Instant::now();

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(completions.len(), 1);
    assert_eq!(before, after, "fixture invocation must not advance tokio time");
}

#[tokio::test]
async fn callback_with_no_statements_fails_coverage() {
    let registry = CallbackRegistry::new();
    registry.register_fn(
        RegistrationSpec::new("with_sql", CallbackKind::Sweep, Schedule::Manual),
        |_request| async {
            observe_statement("SELECT 1");
            CallbackOutcome::active()
        },
    );
    registry.register_fn(
        RegistrationSpec::new("without_sql", CallbackKind::Sweep, Schedule::Manual),
        |_request| async { CallbackOutcome::completed() },
    );
    let coverage = Arc::new(StatementCoverage::new());
    let driver = FixtureDriver::new(registry.clone(), coverage.clone());

    driver.invoke_all().await;
    let error = coverage.ensure_all_contributed(&registry).unwrap_err();

    assert!(error.not_invoked.is_empty(), "{error}");
    assert_eq!(error.no_statements, vec![RegistrationId::new("without_sql")]);
    assert!(error.to_string().contains("without_sql"), "{error}");
}

#[tokio::test]
async fn fixture_driver_invokes_named_registration() {
    let registry = CallbackRegistry::new();
    let registration = registry.register_fn(
        RegistrationSpec::new("named", CallbackKind::BackgroundTask, Schedule::Manual),
        |_request| async {
            observe_statement("SELECT 1");
            CallbackOutcome::active()
        },
    );
    let coverage = Arc::new(StatementCoverage::new());
    let driver = FixtureDriver::new(registry, coverage);

    let completion = driver.invoke(registration.id()).await.unwrap();
    assert_eq!(completion.registration_id, *registration.id());
    assert_eq!(completion.statement_count, 1);
}

#[tokio::test]
async fn explicit_exemption_allows_a_named_non_sql_callback() {
    let registry = CallbackRegistry::new();
    registry.register_fn(
        RegistrationSpec::new("non_sql", CallbackKind::BackgroundTask, Schedule::Manual),
        |_request| async { CallbackOutcome::completed() },
    );
    let coverage = Arc::new(StatementCoverage::new());
    let driver = FixtureDriver::new(registry.clone(), coverage.clone());
    driver.invoke_all().await;

    assert!(coverage.ensure_all_contributed(&registry).is_err());
    coverage
        .ensure_all_contributed_with_exemptions(&registry, &[("non_sql", "OS-only probe")])
        .expect("the explicit exemption covers this registration");
}

#[tokio::test]
async fn catalog_complete_unblocks_waiters_without_polling() {
    let registry = CallbackRegistry::for_fixtures();
    let waiting = registry.clone();
    let waiter = tokio::spawn(async move {
        waiting.wait_until_catalog_complete().await;
    });
    assert!(!registry.catalog_is_complete());
    registry.mark_catalog_complete();
    tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .expect("catalog completion must not require polling")
        .expect("waiter should finish");
    registry.wait_until_catalog_complete().await;
}

#[tokio::test]
async fn exemption_does_not_excuse_a_missing_invocation() {
    let registry = CallbackRegistry::new();
    let never_run = registry.register_fn(
        RegistrationSpec::new("never_run", CallbackKind::BackgroundTask, Schedule::Manual),
        |_request| async { CallbackOutcome::completed() },
    );
    let coverage = Arc::new(StatementCoverage::new());

    let error = coverage
        .ensure_all_contributed_with_exemptions(&registry, &[("never_run", "intentionally not SQL")])
        .unwrap_err();

    assert_eq!(error.not_invoked, vec![never_run.id().clone()]);
    assert!(error.no_statements.is_empty(), "{error}");
}
