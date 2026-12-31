//! Process-wide SQL statement recorder for query-plan regression tests.
//!
//! Zero-overhead when inactive: [`record_stmt`] checks a single relaxed
//! `AtomicBool` before touching any lock or calling into SQLite.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use rusqlite::ffi;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static RECORDED: LazyLock<Mutex<BTreeMap<String, RecordedStatement>>> = LazyLock::new(Mutex::default);

/// One distinct parameterized SQL statement observed during a recording window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedStatement {
    /// SQL text with collapsed whitespace, never bound parameter values.
    pub sql: String,
    /// First `file:line` connection hold caller that executed this statement.
    pub caller: String,
    /// First RPC verb or background task attribution that executed this statement.
    pub attribution: String,
}

/// Active recording guard. Stops recording when dropped.
pub struct StatementRecorder {
    _private: (),
}

impl StatementRecorder {
    /// Begin recording every SQL statement executed on any work DB connection
    /// in this process. Intended for dedicated integration test binaries.
    pub fn start() -> Self {
        RECORDED.lock().unwrap_or_else(|p| p.into_inner()).clear();
        ACTIVE.store(true, Ordering::Release);
        Self { _private: () }
    }

    /// Snapshot all distinct statements recorded so far, sorted by SQL text.
    pub fn snapshot(&self) -> Vec<RecordedStatement> {
        RECORDED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect()
    }
}

impl Drop for StatementRecorder {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
    }
}

/// Fast-path check so inactive callers allocate nothing in the trace hook.
#[inline]
pub(super) fn is_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Called from `read_volume::statement_finished`. Returns immediately unless a
/// [`StatementRecorder`] is alive.
///
/// # Safety
///
/// `stmt` must be a live `sqlite3_stmt` on a connection owned by this thread.
pub(super) unsafe fn record_stmt(stmt: *mut ffi::sqlite3_stmt, caller: &str, attribution: &str) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: `stmt` is live for the duration of the trace callback.
    let ptr = unsafe { ffi::sqlite3_sql(stmt) };
    if ptr.is_null() {
        return;
    }
    // SAFETY: SQLite returns a NUL-terminated UTF-8 statement string.
    let raw = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
    let sql = normalize_sql(&raw);
    if sql.is_empty() {
        return;
    }
    let mut map = RECORDED.lock().unwrap_or_else(|p| p.into_inner());
    map.entry(sql.clone()).or_insert_with(|| RecordedStatement {
        sql,
        caller: caller.to_owned(),
        attribution: attribution.to_owned(),
    });
}

fn normalize_sql(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Explicit, reasoned exception for a statement whose plan intentionally scans
/// an unbounded table (for example, an hourly full-stock retention sweep).
#[derive(Clone, Copy, Debug)]
pub struct PlanException {
    /// Substring uniquely identifying the normalized SQL statement.
    pub sql_contains: &'static str,
    /// Table name that the statement is allowed to scan or Bloom-filter.
    pub table: &'static str,
    /// Why scanning this table is acceptable.
    pub reason: &'static str,
}

/// One offending plan step found by [`check_query_plans`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanViolation {
    pub sql: String,
    pub caller: String,
    pub attribution: String,
    pub table: String,
    pub detail: String,
}

/// Return true for statements that do not plan queries over stored tables.
fn should_skip_statement(sql: &str) -> bool {
    let upper = sql.to_ascii_uppercase();
    for prefix in [
        "PRAGMA ",
        "BEGIN",
        "COMMIT",
        "END",
        "ROLLBACK",
        "SAVEPOINT ",
        "RELEASE ",
        "CREATE ",
        "DROP ",
        "ALTER ",
        "ANALYZE",
        "VACUUM",
        "ATTACH ",
        "DETACH ",
        "REINDEX",
    ] {
        if upper.starts_with(prefix) {
            return true;
        }
    }
    // Plain INSERT ... VALUES without a nested SELECT does not scan tables.
    if upper.starts_with("INSERT ") && !upper.contains(" SELECT ") && !upper.contains("(SELECT ") {
        return true;
    }
    false
}

fn load_base_tables(conn: &rusqlite::Connection) -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(mut stmt) = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'") else {
        return out;
    };
    let rows = stmt.query_map([], |row| row.get::<_, String>(0));
    if let Ok(rows) = rows {
        out.extend(rows.flatten());
    }
    out
}

fn load_index_metadata(conn: &rusqlite::Connection) -> (HashSet<String>, HashMap<String, String>) {
    let mut partial = HashSet::new();
    let mut owners = HashMap::new();
    let Ok(mut stmt) = conn.prepare("SELECT name, tbl_name, sql FROM sqlite_master WHERE type = 'index'") else {
        return (partial, owners);
    };
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    });
    if let Ok(rows) = rows {
        for row in rows.flatten() {
            let (name, tbl_name, sql) = row;
            if sql.is_some_and(|s| s.to_ascii_uppercase().contains(" WHERE ")) {
                partial.insert(name.clone());
            }
            owners.insert(name, tbl_name);
        }
    }
    (partial, owners)
}

fn load_view_cte_names(conn: &rusqlite::Connection) -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(mut stmt) = conn.prepare("SELECT sql FROM sqlite_master WHERE type = 'view' AND sql IS NOT NULL") else {
        return out;
    };
    let rows = stmt.query_map([], |row| row.get::<_, String>(0));
    if let Ok(rows) = rows {
        for sql in rows.flatten() {
            // Strip `CREATE VIEW <name> AS ` prefix before parsing CTEs.
            let upper = sql.to_ascii_uppercase();
            if let Some(pos) = upper.find(" AS ") {
                out.extend(cte_names(&sql[pos + 4..]));
            }
        }
    }
    out
}

/// Extract alias -> real table name mappings from SQLite query text so
/// `SCAN g` in `EXPLAIN QUERY PLAN` resolves to `attention_groups`.
fn table_aliases(sql: &str) -> HashMap<String, String> {
    let mut aliases = HashMap::new();
    let tokens: Vec<&str> = sql
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .collect();
    let keywords: HashSet<&str> = [
        "WHERE",
        "JOIN",
        "INNER",
        "LEFT",
        "RIGHT",
        "CROSS",
        "ON",
        "SET",
        "ORDER",
        "GROUP",
        "HAVING",
        "LIMIT",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "VALUES",
        "SELECT",
        "FROM",
        "AS",
        "AND",
        "OR",
        "INDEXED",
        "NOT",
        "WHEN",
        "THEN",
        "ELSE",
        "END",
        "USING",
        "INTO",
        "BY",
    ]
    .into_iter()
    .collect();
    let mut i = 0;
    while i + 1 < tokens.len() {
        let upper = tokens[i].to_ascii_uppercase();
        if matches!(upper.as_str(), "FROM" | "JOIN" | "UPDATE" | "INTO") {
            let table = tokens[i + 1];
            let table_upper = table.to_ascii_uppercase();
            if !keywords.contains(table_upper.as_str()) {
                let mut j = i + 2;
                if j < tokens.len() && tokens[j].eq_ignore_ascii_case("AS") {
                    j += 1;
                }
                if j < tokens.len() {
                    let candidate = tokens[j];
                    if !keywords.contains(candidate.to_ascii_uppercase().as_str()) {
                        aliases.insert(candidate.to_owned(), table.to_owned());
                    }
                }
                aliases.entry(table.to_owned()).or_insert_with(|| table.to_owned());
            }
        }
        i += 1;
    }
    aliases
}

fn is_non_table_source(name: &str) -> bool {
    let bare = name.split('.').next_back().unwrap_or(name);
    let upper = bare.to_ascii_uppercase();
    bare.starts_with("sqlite_")
        || matches!(
            upper.as_str(),
            "CONSTANT" | "SUBQUERY" | "MATERIALIZE" | "CO-ROUTINE" | "JSON_EACH" | "JSON_TREE" | "LIST"
        )
        || bare.starts_with("virtual")
}

/// Extract CTE names defined in `WITH [RECURSIVE] cte_name[(...)] AS (...)` so
/// `SCAN cte_name` is not mistaken for a base-table scan (SQLite emits the
/// base-table steps separately inside each CTE's `MATERIALIZE` / `CO-ROUTINE`).
fn cte_names(sql: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    let trimmed = sql.trim_start();
    if !trimmed.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("WITH ")) {
        return names;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 5;
    let skip_ws = |idx: &mut usize| {
        while *idx < bytes.len() && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
    };
    let read_ident = |idx: &mut usize| -> String {
        let start = *idx;
        while *idx < bytes.len() && (bytes[*idx].is_ascii_alphanumeric() || bytes[*idx] == b'_') {
            *idx += 1;
        }
        trimmed[start..*idx].to_owned()
    };
    skip_ws(&mut i);
    if trimmed[i..]
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case("RECURSIVE "))
    {
        i += 10;
    }
    loop {
        skip_ws(&mut i);
        let name = read_ident(&mut i);
        if name.is_empty() {
            break;
        }
        skip_ws(&mut i);
        if i < bytes.len() && bytes[i] == b'(' {
            // Skip optional column list `(c1, c2)`.
            let mut depth = 1usize;
            i += 1;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            skip_ws(&mut i);
        }
        if !trimmed[i..].get(..2).is_some_and(|p| p.eq_ignore_ascii_case("AS")) {
            break;
        }
        i += 2;
        skip_ws(&mut i);
        // Optional MATERIALIZED / NOT MATERIALIZED
        for kw in ["NOT ", "MATERIALIZED "] {
            if trimmed[i..].get(..kw.len()).is_some_and(|p| p.eq_ignore_ascii_case(kw)) {
                i += kw.len();
                skip_ws(&mut i);
            }
        }
        if i >= bytes.len() || bytes[i] != b'(' {
            break;
        }
        names.insert(name);
        let mut depth = 1usize;
        i += 1;
        let mut in_single = false;
        while i < bytes.len() && depth > 0 {
            let b = bytes[i];
            if b == b'\'' {
                in_single = !in_single;
            } else if !in_single {
                match b {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
            }
            i += 1;
        }
        skip_ws(&mut i);
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        } else {
            break;
        }
    }
    names
}

/// Inspect `EXPLAIN QUERY PLAN` for every recorded statement against `conn`.
///
/// Fails when a plan performs a full `SCAN <table>` (including scanning a
/// non-partial index) or builds a `BLOOM FILTER ON <table>` over any table not
/// in `bounded_tables` and not matched by an explicit [`PlanException`].
/// Partial indexes (those created with a `WHERE` clause) are allowed because
/// they hold a filtered live subset rather than the full table history.
pub fn check_query_plans(
    conn: &rusqlite::Connection,
    statements: &[RecordedStatement],
    bounded_tables: &[&str],
    allowlist: &[PlanException],
) -> Vec<PlanViolation> {
    let base_tables = load_base_tables(conn);
    let (partial_indexes, index_owners) = load_index_metadata(conn);
    let view_ctes = load_view_cte_names(conn);
    let bounded: HashSet<&str> = bounded_tables.iter().copied().collect();
    let mut violations = Vec::new();

    for rec in statements {
        if should_skip_statement(&rec.sql) {
            continue;
        }
        let explain = format!("EXPLAIN QUERY PLAN {}", rec.sql);
        let Ok(mut stmt) = conn.prepare(&explain) else {
            continue;
        };
        let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(3)) else {
            continue;
        };
        let steps: Vec<String> = rows.flatten().collect();
        let aliases = table_aliases(&rec.sql);
        let mut ctes = cte_names(&rec.sql);
        ctes.extend(view_ctes.iter().cloned());
        for detail in steps {
            let (raw_target, index_used) = if let Some(rest) = detail.strip_prefix("SCAN ") {
                let mut parts = rest.split_whitespace();
                let Some(target) = parts.next() else {
                    continue;
                };
                if target == "CONSTANT" || target == "SUBQUERY" || target == "MATERIALIZE" || target == "CO-ROUTINE" {
                    continue;
                }
                let index_name = rest
                    .split("INDEX ")
                    .nth(1)
                    .and_then(|after| after.split_whitespace().next());
                (target, index_name)
            } else if let Some(rest) = detail.strip_prefix("BLOOM FILTER ON ") {
                let Some(target) = rest.split_whitespace().next() else {
                    continue;
                };
                (target, None)
            } else {
                continue;
            };
            if is_non_table_source(raw_target) || ctes.contains(raw_target) {
                continue;
            }
            if let Some(idx) = index_used
                && partial_indexes.contains(idx)
            {
                continue;
            }
            // Also skip virtual table scans like `SCAN json_each VIRTUAL TABLE INDEX 1:`
            if detail.contains("VIRTUAL TABLE") {
                continue;
            }
            let table = index_used
                .and_then(|idx| index_owners.get(idx).map(String::as_str))
                .or_else(|| aliases.get(raw_target).map(String::as_str))
                .unwrap_or(raw_target);
            if !base_tables.contains(table)
                || bounded.contains(table)
                || is_non_table_source(table)
                || ctes.contains(table)
            {
                continue;
            }
            if allowlist
                .iter()
                .any(|exc| exc.table == table && rec.sql.contains(exc.sql_contains))
            {
                continue;
            }
            violations.push(PlanViolation {
                sql: rec.sql.clone(),
                caller: rec.caller.clone(),
                attribution: rec.attribution.clone(),
                table: table.to_owned(),
                detail,
            });
        }
    }
    violations
}
