//! SQLite call observations and task attribution; never changes lock policy.
use std::{
    cell::RefCell,
    collections::HashMap,
    future::Future,
    panic::Location,
    rc::Rc,
    sync::{Arc, LazyLock, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};

pub mod read_volume;
pub mod size_report;

// Tests can observe annotation SQL even while its statement counter owns
// SQLite's single trace hook. The observer is scoped to the test thread.
#[cfg(test)]
thread_local! {
    pub(super) static SQL_OBSERVER: std::cell::Cell<Option<fn(&str)>> = const { std::cell::Cell::new(None) };
}

/// Counts the statements a connection runs while this is alive, including
/// nested helper queries, through a temporary SQLite statement trace callback
/// that is removed on drop.
///
/// Install one per projection and read [`Self::total`] at the points of
/// interest: a connection has a single trace callback, so a second counter on
/// the same connection would replace this one and remove it when dropped.
///
/// The callback is shared with [`read_volume`]: while a counter is installed
/// it keeps forwarding finished statements there, and dropping it puts the
/// read-volume callback back.
pub(super) struct StatementCounter<'conn> {
    conn: &'conn rusqlite::Connection,
    // Boxed so the address SQLite holds stays put when the counter moves.
    statements: Box<std::cell::Cell<u64>>,
}

impl<'conn> StatementCounter<'conn> {
    pub(super) fn install(conn: &'conn rusqlite::Connection) -> Self {
        use std::ffi::{c_int, c_uint, c_void};
        unsafe extern "C" fn count(
            event: c_uint,
            context: *mut c_void,
            subject: *mut c_void,
            detail: *mut c_void,
        ) -> c_int {
            if event == rusqlite::ffi::SQLITE_TRACE_PROFILE as c_uint {
                // SAFETY: a profile event carries the finished statement and
                // a pointer to its run time in nanoseconds.
                unsafe { read_volume::statement_finished(subject.cast(), *detail.cast::<i64>()) };
                return 0;
            }
            // SAFETY: the cell lives until the trace is removed in `drop`.
            // SQLite invokes this callback synchronously on the connection's
            // thread, never while `total` is reading the cell.
            let statements = unsafe { &*context.cast::<std::cell::Cell<u64>>() };
            statements.set(statements.get() + 1);
            #[cfg(test)]
            SQL_OBSERVER.with(|observer| {
                if let Some(observe) = observer.get() {
                    // SAFETY: SQLITE_TRACE_STMT supplies a live sqlite3_stmt.
                    let sql = unsafe { rusqlite::ffi::sqlite3_sql(subject.cast()) };
                    if !sql.is_null() {
                        observe(&unsafe { std::ffi::CStr::from_ptr(sql) }.to_string_lossy());
                    }
                }
            });
            0
        }
        let statements = Box::new(std::cell::Cell::new(0u64));
        // SAFETY: exclusive synchronous use of the connection's trace hook;
        // `drop` removes it before the cell or the connection can go away.
        unsafe {
            rusqlite::ffi::sqlite3_trace_v2(
                conn.handle(),
                (rusqlite::ffi::SQLITE_TRACE_STMT | rusqlite::ffi::SQLITE_TRACE_PROFILE) as c_uint,
                Some(count),
                std::ptr::from_ref::<std::cell::Cell<u64>>(&statements)
                    .cast_mut()
                    .cast(),
            );
        }
        Self { conn, statements }
    }

    /// Statements run on the connection since this counter was installed.
    pub(super) fn total(&self) -> u64 {
        self.statements.get()
    }
}

impl Drop for StatementCounter<'_> {
    fn drop(&mut self) {
        // The borrowed connection outlives this counter, including during
        // unwinding. Replacing the callback is what stops SQLite referring to
        // the cell; the replacement takes no context.
        read_volume::install(self.conn);
    }
}

/// Count the statements `work` runs on `conn`. See [`StatementCounter`] for
/// the one-callback-per-connection limit: `work` must not count on `conn`
/// itself.
pub(super) fn count_statements<T>(conn: &rusqlite::Connection, work: impl FnOnce() -> T) -> (T, u64) {
    let counter = StatementCounter::install(conn);
    let result = work();
    let statements = counter.total();
    (result, statements)
}

#[derive(Clone, Debug, Default)]
pub struct Attribution {
    pub verb: String,
    pub request_id: String,
    pub session_id: String,
    pub background: String,
}

tokio::task_local! { static CONTEXT: Attribution; }

impl Attribution {
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        CONTEXT.scope(self, future).await
    }
}

/// Preserve RPC attribution in child tasks; otherwise name the spawning loop.
#[track_caller]
pub fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let caller = Location::caller();
    let attribution = CONTEXT.try_with(Clone::clone).unwrap_or_else(|_| Attribution {
        background: format!("{} @ {caller}", std::any::type_name::<F>()),
        ..Attribution::default()
    });
    boss_task_scope::spawn(attribution.scope(future))
}

/// Task-local values do not cross Tokio's blocking boundary automatically.
#[track_caller]
pub fn spawn_blocking<F, R>(work: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let caller = Location::caller();
    let attribution = CONTEXT.try_with(Clone::clone).unwrap_or_else(|_| Attribution {
        background: format!("{} @ {caller}", std::any::type_name::<F>()),
        ..Attribution::default()
    });
    tokio::task::spawn_blocking(move || CONTEXT.sync_scope(attribution, work))
}

boss_metrics::register_counter!(
    DATABASE_BUSY,
    "work_database_busy",
    "SQLite BUSY statement failures, including rate-limited holder diagnostics."
);

pub fn register_metrics(registry: &boss_metrics::Registry) {
    registry.register_counter(&DATABASE_BUSY);
    read_volume::register_metrics(registry);
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct Observation {
    pub caller: &'static Location<'static>,
    pub attribution: Attribution,
    database: String,
    metrics: std::sync::Arc<boss_metrics::Registry>,
    query_time: std::cell::Cell<Duration>,
    writing: std::cell::Cell<bool>,
    reads: read_volume::Tracker,
}

#[derive(Default)]
pub(super) struct ActiveObservations(Vec<(usize, Rc<Observation>)>);

impl ActiveObservations {
    pub(super) fn get(&self, id: &usize) -> Option<&Rc<Observation>> {
        self.0.iter().find_map(|(k, v)| (k == id).then_some(v))
    }

    pub(super) fn insert(&mut self, id: usize, observation: Rc<Observation>) {
        if let Some(entry) = self.0.iter_mut().find(|(k, _)| *k == id) {
            entry.1 = observation;
        } else {
            self.0.push((id, observation));
        }
    }

    pub(super) fn remove(&mut self, id: &usize) {
        if let Some(idx) = self.0.iter().position(|(k, _)| k == id) {
            self.0.swap_remove(idx);
        }
    }
}

impl std::ops::Index<&usize> for ActiveObservations {
    type Output = Rc<Observation>;

    fn index(&self, id: &usize) -> &Self::Output {
        self.get(id).expect("active observation for connection")
    }
}

thread_local! {
    // A connection guard cannot migrate between threads. Avoid a global lock
    // and RandomState SipHash for every returned row and statement trace: at
    // most 1-2 connections are active on a thread at once.
    static ACTIVE: RefCell<ActiveObservations> = RefCell::default();
}

#[derive(Clone, Debug)]
struct Holder {
    caller: &'static Location<'static>,
    attribution: Attribution,
    database: String,
    since: Instant,
}

#[derive(Default)]
struct BusyCount {
    total: u64,
    suppressed: u64,
    last_dump: Option<Instant>,
}

static HOLDERS: LazyLock<Mutex<HashMap<usize, Holder>>> = LazyLock::new(Mutex::default);
static BUSY: LazyLock<Mutex<HashMap<&'static Location<'static>, BusyCount>>> = LazyLock::new(Mutex::default);

pub(super) fn start(
    conn: &rusqlite::Connection,
    caller: &'static Location<'static>,
    metrics: std::sync::Arc<boss_metrics::Registry>,
) -> (usize, Rc<Observation>) {
    rusqlite::trace::set_call_observer(observe);
    // SAFETY: identity only; never dereferenced or used across threads.
    let id = unsafe { conn.handle() } as usize;
    let observation = Rc::new(
        Observation::builder()
            .caller(caller)
            .attribution(CONTEXT.try_with(Clone::clone).unwrap_or_else(|_| Attribution {
                background: caller.file().to_owned(),
                ..Attribution::default()
            }))
            .database(conn.path().unwrap_or(":memory:"))
            .metrics(metrics)
            .query_time(std::cell::Cell::new(Duration::ZERO))
            .writing(std::cell::Cell::new(false))
            .reads(read_volume::Tracker::start(conn))
            .build(),
    );
    ACTIVE.with_borrow_mut(|active| active.insert(id, observation.clone()));
    (id, observation)
}

/// Independent WorkDb connections need the same observations.
pub struct OwnedConnection {
    connection: Option<rusqlite::Connection>,
    id: usize,
    observation: Rc<Observation>,
    acquired: Instant,
    scope: read_volume::Scope,
}

impl OwnedConnection {
    pub(super) fn new_with_scope(
        connection: rusqlite::Connection,
        metrics: std::sync::Arc<boss_metrics::Registry>,
        caller: &'static Location<'static>,
        scope: read_volume::Scope,
    ) -> Self {
        let (id, observation) = start(&connection, caller, metrics);
        Self {
            connection: Some(connection),
            id,
            observation,
            acquired: Instant::now(),
            scope,
        }
    }

    #[cfg(test)]
    pub(crate) fn caller(&self) -> &'static Location<'static> {
        self.observation.caller
    }
}

impl std::ops::Deref for OwnedConnection {
    type Target = rusqlite::Connection;
    fn deref(&self) -> &Self::Target {
        self.connection.as_ref().expect("live independent connection")
    }
}

impl std::ops::DerefMut for OwnedConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection.as_mut().expect("live independent connection")
    }
}

impl Drop for OwnedConnection {
    fn drop(&mut self) {
        let reads = self.connection.as_ref().map(|conn| self.observation.finish_reads(conn));
        drop(self.connection.take());
        finish(self.id);
        let held = self.acquired.elapsed();
        if let Some(reads) = &reads {
            read_volume::record(
                self.observation.caller,
                &self.observation.attribution,
                held,
                reads,
                self.scope,
            );
        }
        if held >= Duration::from_millis(100) {
            tracing::warn!(wait_ms = 0, held_ms = held.as_millis() as u64,
                query_ms = self.observation.query_time().as_secs_f64() * 1000.0,
                caller = %self.observation.caller, attribution = ?self.observation.attribution,
                "work DB connection lock timing");
        }
    }
}

pub(super) fn finish(id: usize) {
    ACTIVE.with_borrow_mut(|active| active.remove(&id));
    HOLDERS.lock().unwrap().remove(&id);
}

impl Observation {
    pub(super) fn query_time(&self) -> Duration {
        self.query_time.get()
    }

    /// Close this hold's read accounting. Call while `conn` is still held.
    pub(super) fn finish_reads(&self, conn: &rusqlite::Connection) -> read_volume::HoldReads {
        self.reads.finish(conn)
    }

    #[cfg(test)]
    pub(super) fn reset_reads(&self, conn: &rusqlite::Connection) {
        self.reads.reset(conn);
    }

    fn set_writing(&self, id: usize, writing: bool) {
        if self.writing.replace(writing) == writing {
            return;
        }
        let mut holders = HOLDERS.lock().unwrap();
        if writing {
            holders.insert(
                id,
                Holder {
                    caller: self.caller,
                    attribution: self.attribution.clone(),
                    database: self.database.clone(),
                    since: Instant::now(),
                },
            );
        } else {
            holders.remove(&id);
        }
    }
}

/// Read-only connections install no write observers but still report what
/// they read.
pub(super) fn install_read_observer(conn: &rusqlite::Connection) {
    read_volume::install(conn);
}

/// A same-connection row-write observer. The engine's in-memory live-worker
/// board projection uses it to invalidate cached inputs from the write that
/// changed them, so a snapshot never has to poll the database for freshness.
///
/// The callback runs synchronously on the writing thread, before the write
/// commits. It must therefore be cheap and must not execute SQL; bumping an
/// in-memory epoch is the intended use. A rolled-back write conservatively
/// invalidates too, which only costs a recompute.
pub type DataChangeObserver = dyn Fn(&str) + Send + Sync + 'static;

/// Observers are keyed by the SQLite connection handle the update hook belongs
/// to. Weak references keep a dropped engine's projection from being retained
/// by the registry; the projection owns the strong observer reference.
static DATA_CHANGE_OBSERVERS: LazyLock<Mutex<HashMap<usize, Weak<DataChangeObserver>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The tables an observer is interested in. Registered once by the engine
/// before any writes; a write to any other table skips the registry entirely.
static OBSERVED_TABLES: OnceLock<&'static [&'static str]> = OnceLock::new();

/// Restrict observer callbacks to `tables`. The first registration wins; the
/// engine has one projection with one table set.
pub fn observe_tables(tables: &'static [&'static str]) {
    let _ = OBSERVED_TABLES.set(tables);
}

fn should_notify(table: &str) -> bool {
    OBSERVED_TABLES.get().is_none_or(|tables| tables.contains(&table))
}

/// Install `observer` for the connection's row-write hook, replacing any
/// previous observer on that connection. The caller keeps `observer` alive.
pub fn set_data_change_observer(conn: &rusqlite::Connection, observer: Arc<DataChangeObserver>) {
    // SAFETY: the handle is only used as an identity key; the update hook
    // registered by `install_update_observer` receives the same value.
    let id = unsafe { conn.handle() } as usize;
    DATA_CHANGE_OBSERVERS
        .lock()
        .expect("data change observer registry poisoned")
        .insert(id, Arc::downgrade(&observer));
}

fn notify_data_changed(id: usize, table: &str) {
    let observer = DATA_CHANGE_OBSERVERS
        .lock()
        .expect("data change observer registry poisoned")
        .get(&id)
        .and_then(Weak::upgrade);
    if let Some(observer) = observer {
        observer(table);
    }
}

/// Called once a write actually changes a row, including autocommit writes
/// that may still be executing when another connection reports BUSY.
pub(super) fn install_update_observer(conn: &rusqlite::Connection) {
    read_volume::install(conn);
    // SAFETY: callbacks run synchronously on this connection's thread. The
    // progress callback only inspects transaction state; it never executes SQL.
    let id = unsafe { conn.handle() } as usize;
    conn.update_hook(Some(move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
        ACTIVE.with_borrow(|active| {
            if let Some(observation) = active.get(&id) {
                observation.set_writing(id, true);
            }
        });
        if should_notify(table) {
            notify_data_changed(id, table);
        }
    }));
    // A no-op UPDATE can hold the writer while scanning many rows without
    // firing an update hook. Observe that ownership during execution, too.
    conn.progress_handler(
        1000,
        Some(move || {
            let writing = unsafe {
                rusqlite::ffi::sqlite3_txn_state(id as *mut rusqlite::ffi::sqlite3, c"main".as_ptr())
                    == rusqlite::ffi::SQLITE_TXN_WRITE
            };
            ACTIVE.with_borrow(|active| {
                if let Some(observation) = active.get(&id) {
                    observation.set_writing(id, writing);
                }
            });
            false
        }),
    );
}

fn observe(call: rusqlite::trace::CallObservation) {
    ACTIVE.with_borrow(|active| {
        let Some(observation) = active.get(&call.connection) else {
            return;
        };
        observation.query_time.set(observation.query_time.get() + call.elapsed);
        observation.set_writing(
            call.connection,
            call.transaction_state == rusqlite::ffi::SQLITE_TXN_WRITE,
        );
        if call.result & 0xff == rusqlite::ffi::SQLITE_BUSY {
            report_busy(observation, call.result);
        }
    });
}

fn report_busy(observation: &Observation, result: i32) {
    DATABASE_BUSY.inc(&observation.metrics);
    let (total, suppressed) = {
        let mut counts = BUSY.lock().unwrap();
        let count = counts.entry(observation.caller).or_default();
        count.total += 1;
        if count
            .last_dump
            .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
        {
            count.suppressed += 1;
            return;
        }
        count.last_dump = Some(Instant::now());
        (count.total, std::mem::take(&mut count.suppressed))
    };
    let holders: Vec<_> = HOLDERS
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, holder)| holder.database == observation.database)
        .map(|(id, holder)| {
            format!(
                "connection={id:x} caller={} attribution={:?} held_ms={}",
                holder.caller,
                holder.attribution,
                holder.since.elapsed().as_millis()
            )
        })
        .collect();
    tracing::warn!(caller = %observation.caller, attribution = ?observation.attribution,
        sqlite_result = result, busy_count = total, suppressed_dumps = suppressed, ?holders,
        "work DB SQLITE_BUSY holder diagnostic");
}

/// Included in read-admission dumps so the named RPC stage can be connected
/// to a SQLite writer, including a background sweep outside the read lanes.
pub fn holder_snapshot() -> Vec<String> {
    HOLDERS
        .lock()
        .unwrap()
        .iter()
        .map(|(id, holder)| {
            format!(
                "connection={id:x} caller={} attribution={:?} held_ms={}",
                holder.caller,
                holder.attribution,
                holder.since.elapsed().as_millis()
            )
        })
        .collect()
}

#[cfg(test)]
mod tests;
