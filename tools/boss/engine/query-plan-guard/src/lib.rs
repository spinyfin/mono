//! Test-only `EXPLAIN QUERY PLAN` checker for recorded SQL statements.
//!
//! Consumes [`RecordedStatement`] snapshots captured by
//! `boss_work_db::db_diagnostics::statement_recorder::StatementRecorder` and
//! reports any full table scan, non-exempt partial/full index scan, Bloom
//! filter, automatic index construction, unresolved scan target, or
//! prepare/explain failure.

use std::collections::{HashMap, HashSet};
mod scan_sources;

pub use boss_work_db::db_diagnostics::statement_recorder::RecordedStatement;

/// Explicit, reasoned exception for a statement whose plan intentionally scans
/// an unbounded table (for example, an hourly full-stock retention sweep).
#[derive(Clone, Copy, Debug)]
pub struct PlanException {
    /// Substring uniquely identifying the normalized SQL statement.
    pub sql_contains: &'static str,
    /// Table name that the statement is allowed to scan, Bloom-filter, or
    /// build an automatic index over.
    pub table: &'static str,
    /// Cadence and bound explaining why this scan is acceptable.
    pub reason: &'static str,
}

/// Explicit, reasoned allowlist entry for a partial index whose `WHERE`
/// predicate guarantees it holds only a bounded live subset rather than
/// growing with historical rows.
#[derive(Clone, Copy, Debug)]
pub struct LiveSubsetIndex {
    /// Exact SQLite index name.
    pub name: &'static str,
    /// Why this partial index stays bounded to a live subset.
    pub reason: &'static str,
}

/// One offending plan step or checker error found by [`check_query_plans`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanViolation {
    pub sql: String,
    pub caller: String,
    pub attribution: String,
    pub table: String,
    pub detail: String,
}

/// Configuration for [`check_query_plans`].
#[derive(Clone, Copy, Debug, Default)]
pub struct PlanCheckConfig<'a> {
    /// Tables whose row count is bounded by config, live slots, or singletons.
    pub bounded_tables: &'a [&'a str],
    /// Partial indexes proven to hold only a bounded live subset.
    pub live_subset_indexes: &'a [LiveSubsetIndex],
    /// Explicit per-statement scan exceptions.
    pub allowlist: &'a [PlanException],
}

/// Return true for statements that do not plan queries over stored tables.
fn should_skip_statement(sql: &str) -> bool {
    let upper = sql.trim_start().to_ascii_uppercase();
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

fn load_base_tables(conn: &rusqlite::Connection) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    rows.collect()
}

fn load_index_owners(conn: &rusqlite::Connection) -> rusqlite::Result<HashMap<String, String>> {
    let mut stmt = conn.prepare("SELECT name, tbl_name FROM sqlite_master WHERE type = 'index'")?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    rows.collect()
}

struct ViewInfo {
    ctes: HashSet<String>,
    aliases: HashMap<String, String>,
    body: String,
}

fn load_views(conn: &rusqlite::Connection) -> rusqlite::Result<HashMap<String, ViewInfo>> {
    let mut stmt = conn.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'view' AND sql IS NOT NULL")?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    let mut out = HashMap::new();
    for row in rows {
        let (name, sql) = row?;
        let body = tokenize(&sql)
            .into_iter()
            .find_map(|tok| match tok {
                Tok::Word(word) if word.eq_ignore_ascii_case("AS") => {
                    let end = word.as_ptr() as usize - sql.as_ptr() as usize + word.len();
                    Some(sql[end..].to_owned())
                }
                _ => None,
            })
            .unwrap_or_default();
        let ctes = cte_names(&body);
        let aliases = table_aliases(&body);
        out.insert(name, ViewInfo { ctes, aliases, body });
    }
    Ok(out)
}

/// Tokenize SQL identifiers and punctuation we care about (commas and parens)
/// while skipping single-quoted string literals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tok<'a> {
    Word(&'a str),
    Comma,
    LParen,
    RParen,
}

fn tokenize(sql: &str) -> Vec<Tok<'_>> {
    let mut toks = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        i += 1;
                        if i < bytes.len() && bytes[i] == b'\'' {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b',' => {
                toks.push(Tok::Comma);
                i += 1;
            }
            b'(' => {
                toks.push(Tok::LParen);
                i += 1;
            }
            b')' => {
                toks.push(Tok::RParen);
                i += 1;
            }
            b if b.is_ascii_alphanumeric() || b == b'_' => {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                toks.push(Tok::Word(&sql[start..i]));
            }
            _ => {
                i += 1;
            }
        }
    }
    toks
}

/// Collect view CTE names and aliases for views referenced directly or
/// transitively by `sql`.
fn referenced_view_context(sql: &str, views: &HashMap<String, ViewInfo>) -> (HashSet<String>, HashMap<String, String>) {
    let mut ctes = HashSet::new();
    let mut aliases = HashMap::new();
    let mut visited = HashSet::new();
    let mut stack = vec![sql];
    while let Some(text) = stack.pop() {
        for tok in tokenize(text) {
            if let Tok::Word(word) = tok
                && let Some(info) = views.get(word)
                && visited.insert(word)
            {
                ctes.extend(info.ctes.iter().cloned());
                for (alias, table) in &info.aliases {
                    aliases.entry(alias.clone()).or_insert_with(|| table.clone());
                }
                stack.push(&info.body);
            }
        }
    }
    (ctes, aliases)
}

fn is_clause_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "WHERE"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "NATURAL"
            | "ON"
            | "SET"
            | "ORDER"
            | "GROUP"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "VALUES"
            | "SELECT"
            | "FROM"
            | "AS"
            | "AND"
            | "OR"
            | "INDEXED"
            | "NOT"
            | "WHEN"
            | "THEN"
            | "ELSE"
            | "END"
            | "USING"
            | "INTO"
            | "BY"
            | "WINDOW"
            | "RETURNING"
    )
}

/// Extract alias -> real table name mappings from SQLite query text, including
/// comma joins (`FROM a x, b y`), so `SCAN g` in `EXPLAIN QUERY PLAN` resolves
/// to `attention_groups`.
fn table_aliases(sql: &str) -> HashMap<String, String> {
    let mut aliases = HashMap::new();
    let toks = tokenize(sql);
    let mut i = 0;

    let parse_source = |idx: &mut usize, aliases: &mut HashMap<String, String>| {
        if *idx >= toks.len() {
            return false;
        }
        let Tok::Word(table) = toks[*idx] else {
            return false;
        };
        if is_clause_keyword(table) {
            return false;
        }
        *idx += 1;
        // Skip optional table-valued function args like `json_each(?1)`.
        if *idx < toks.len() && toks[*idx] == Tok::LParen {
            let mut depth = 1usize;
            *idx += 1;
            while *idx < toks.len() && depth > 0 {
                match toks[*idx] {
                    Tok::LParen => depth += 1,
                    Tok::RParen => depth -= 1,
                    _ => {}
                }
                *idx += 1;
            }
        }
        let mut j = *idx;
        if j < toks.len() && matches!(toks[j], Tok::Word(w) if w.eq_ignore_ascii_case("AS")) {
            j += 1;
        }
        if j < toks.len()
            && let Tok::Word(candidate) = toks[j]
            && !is_clause_keyword(candidate)
        {
            aliases.insert(candidate.to_owned(), table.to_owned());
            *idx = j + 1;
        }
        aliases.entry(table.to_owned()).or_insert_with(|| table.to_owned());
        // Skip optional `INDEXED BY <idx>` / `NOT INDEXED`.
        if *idx + 1 < toks.len()
            && matches!(toks[*idx], Tok::Word(w) if w.eq_ignore_ascii_case("INDEXED"))
            && matches!(toks[*idx + 1], Tok::Word(w) if w.eq_ignore_ascii_case("BY"))
        {
            *idx += 3.min(toks.len() - *idx);
        } else if *idx + 1 < toks.len()
            && matches!(toks[*idx], Tok::Word(w) if w.eq_ignore_ascii_case("NOT"))
            && matches!(toks[*idx + 1], Tok::Word(w) if w.eq_ignore_ascii_case("INDEXED"))
        {
            *idx += 2;
        }
        true
    };

    while i + 1 < toks.len() {
        if let Tok::Word(word) = toks[i] {
            let upper = word.to_ascii_uppercase();
            if upper == "FROM" {
                i += 1;
                loop {
                    if !parse_source(&mut i, &mut aliases) {
                        break;
                    }
                    if i < toks.len() && toks[i] == Tok::Comma {
                        i += 1;
                        continue;
                    }
                    break;
                }
                continue;
            } else if matches!(upper.as_str(), "JOIN" | "UPDATE" | "INTO") {
                i += 1;
                parse_source(&mut i, &mut aliases);
                continue;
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
        || (bare.starts_with("(subquery-") && bare.ends_with(')'))
        || matches!(
            upper.as_str(),
            "CONSTANT" | "SUBQUERY" | "MATERIALIZE" | "CO-ROUTINE" | "JSON_EACH" | "JSON_TREE" | "LIST"
        )
        || bare.starts_with("virtual")
}

/// Extract CTE names defined in any `WITH [RECURSIVE] cte_name[(...)] AS (...)`
/// clause in `sql` (including CTEs inside view bodies or subqueries) so
/// `SCAN cte_name` is not mistaken for a base-table scan (SQLite emits the
/// base-table steps separately inside each CTE's `MATERIALIZE` / `CO-ROUTINE`).
fn cte_names(sql: &str) -> HashSet<String> {
    let toks = tokenize(sql);
    let mut names = HashSet::new();
    collect_cte_names(&toks, &mut names);
    names
}

/// Extract aliases of derived subqueries (`FROM (...) [AS] alias` or
/// `JOIN (...) [AS] alias`) so SQLite's `SCAN alias` step is recognized as
/// scanning the subquery rather than an unresolved base table.
fn derived_table_aliases(sql: &str) -> HashSet<String> {
    let toks = tokenize(sql);
    let mut names = HashSet::new();
    let mut i = 0;
    while i < toks.len() {
        let is_from_or_join = matches!(
            toks[i],
            Tok::Word(w) if w.eq_ignore_ascii_case("FROM") || w.eq_ignore_ascii_case("JOIN")
        );
        if is_from_or_join && matches!(toks.get(i + 1), Some(Tok::LParen)) {
            let mut depth = 1usize;
            let mut j = i + 2;
            while j < toks.len() && depth > 0 {
                match toks[j] {
                    Tok::LParen => depth += 1,
                    Tok::RParen => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if matches!(toks.get(j), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("AS")) {
                j += 1;
            }
            if let Some(Tok::Word(alias)) = toks.get(j)
                && !matches!(
                    alias.to_ascii_uppercase().as_str(),
                    "WHERE"
                        | "ON"
                        | "USING"
                        | "GROUP"
                        | "ORDER"
                        | "HAVING"
                        | "LIMIT"
                        | "UNION"
                        | "INTERSECT"
                        | "EXCEPT"
                        | "JOIN"
                        | "INNER"
                        | "LEFT"
                        | "RIGHT"
                        | "FULL"
                        | "CROSS"
                        | "NATURAL"
                        | "SET"
                        | "VALUES"
                )
            {
                names.insert((*alias).to_owned());
            }
        }
        i += 1;
    }
    names
}

fn collect_cte_names(toks: &[Tok<'_>], names: &mut HashSet<String>) {
    let mut i = 0;
    while i < toks.len() {
        let Tok::Word(w) = toks[i] else {
            i += 1;
            continue;
        };
        if !w.eq_ignore_ascii_case("WITH") {
            i += 1;
            continue;
        }
        i += 1;
        if let Some(Tok::Word(r)) = toks.get(i)
            && r.eq_ignore_ascii_case("RECURSIVE")
        {
            i += 1;
        }
        while let Some(Tok::Word(name)) = toks.get(i) {
            i += 1;
            // Optional column list: cte(a, b, c)
            if matches!(toks.get(i), Some(Tok::LParen)) {
                let mut depth = 1usize;
                i += 1;
                while i < toks.len() && depth > 0 {
                    match toks[i] {
                        Tok::LParen => depth += 1,
                        Tok::RParen => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
            if !matches!(toks.get(i), Some(Tok::Word(kw)) if kw.eq_ignore_ascii_case("AS")) {
                break;
            }
            i += 1;
            // Optional NOT MATERIALIZED / MATERIALIZED
            while let Some(Tok::Word(kw)) = toks.get(i) {
                if kw.eq_ignore_ascii_case("NOT") || kw.eq_ignore_ascii_case("MATERIALIZED") {
                    i += 1;
                } else {
                    break;
                }
            }
            if !matches!(toks.get(i), Some(Tok::LParen)) {
                break;
            }
            names.insert((*name).to_owned());
            let body_start = i + 1;
            let mut depth = 1usize;
            i += 1;
            while i < toks.len() && depth > 0 {
                match toks[i] {
                    Tok::LParen => depth += 1,
                    Tok::RParen => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            let body_end = i.saturating_sub(1);
            collect_cte_names(&toks[body_start..body_end], names);
            if matches!(toks.get(i), Some(Tok::Comma)) {
                i += 1;
            } else {
                break;
            }
        }
    }
}

/// Inspect `EXPLAIN QUERY PLAN` for every recorded statement against `conn`.
///
/// Fails closed:
/// - Explains parameterized statements via `Statement::raw_query` so SQLite
///   plans them with unknown parameter values instead of failing parameter
///   count checks.
/// - Reports a violation when a recorded statement cannot be prepared,
///   explained, or produces a row error.
/// - Reports a violation for any `SCAN <table>`, `BLOOM FILTER ON <table>`, or
///   `USING AUTOMATIC ...` step over a table not in `bounded_tables` and not
///   matched by an explicit [`PlanException`].
/// - Only exempts partial indexes explicitly listed in `live_subset_indexes`.
/// - Reports a violation when a scan target is neither a known CTE/subquery
///   nor a resolvable base table.
pub fn check_query_plans(
    conn: &rusqlite::Connection,
    statements: &[RecordedStatement],
    config: &PlanCheckConfig<'_>,
) -> Vec<PlanViolation> {
    let base_tables = load_base_tables(conn).expect("load sqlite_master tables");
    let index_owners = load_index_owners(conn).expect("load sqlite_master indexes");
    let views = load_views(conn).expect("load sqlite_master views");
    let roots = scan_sources::roots(conn).expect("load sqlite_master root pages");
    let bounded: HashSet<&str> = config.bounded_tables.iter().copied().collect();
    let mut violations = Vec::new();
    let mut live_indexes = HashSet::new();
    for index in config.live_subset_indexes {
        let partial: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master m, pragma_index_list(m.tbl_name) p WHERE m.type = 'index' AND m.name = ?1 AND p.name = m.name AND p.partial = 1)",
                [index.name],
                |row| row.get(0),
            )
            .expect("validate live subset index");
        if partial {
            live_indexes.insert(index.name);
        } else {
            violations.push(PlanViolation {
                sql: String::new(),
                caller: "live_subset_indexes".to_owned(),
                attribution: "configuration".to_owned(),
                table: index_owners.get(index.name).cloned().unwrap_or_default(),
                detail: format!(
                    "live_subset_indexes entry {} is missing or has no WHERE clause",
                    index.name
                ),
            });
        }
    }

    for rec in statements {
        if should_skip_statement(&rec.sql) {
            continue;
        }
        let explain = format!("EXPLAIN QUERY PLAN {}", rec.sql);
        let mut stmt = match conn.prepare(&explain) {
            Ok(stmt) => stmt,
            Err(err) => {
                violations.push(PlanViolation {
                    sql: rec.sql.clone(),
                    caller: rec.caller.clone(),
                    attribution: rec.attribution.clone(),
                    table: "<explain_error>".to_owned(),
                    detail: format!("failed to prepare EXPLAIN QUERY PLAN: {err}"),
                });
                continue;
            }
        };
        let mut steps = Vec::new();
        let mut row_err = None;
        let mut rows = stmt.raw_query();
        loop {
            match rows.next() {
                Ok(Some(row)) => match row.get::<_, String>(3) {
                    Ok(detail) => steps.push(detail),
                    Err(err) => {
                        row_err = Some(err);
                        break;
                    }
                },
                Ok(None) => break,
                Err(err) => {
                    row_err = Some(err);
                    break;
                }
            }
        }
        if let Some(err) = row_err {
            violations.push(PlanViolation {
                sql: rec.sql.clone(),
                caller: rec.caller.clone(),
                attribution: rec.attribution.clone(),
                table: "<explain_error>".to_owned(),
                detail: format!("failed to explain query plan: {err}"),
            });
            continue;
        }

        if steps
            .iter()
            .any(|step| step.starts_with("SCAN ") && !step.contains("VIRTUAL TABLE"))
        {
            match scan_sources::scans(conn, &rec.sql, &roots) {
                Ok(sources) => {
                    for source in sources {
                        if is_non_table_source(&source.table)
                            || bounded.contains(source.table.as_str())
                            || source.index.as_deref().is_some_and(|i| live_indexes.contains(i))
                            || config
                                .allowlist
                                .iter()
                                .any(|e| e.table == source.table && rec.sql.contains(e.sql_contains))
                        {
                            continue;
                        }
                        violations.push(PlanViolation {
                            sql: rec.sql.clone(),
                            caller: rec.caller.clone(),
                            attribution: rec.attribution.clone(),
                            table: source.table.clone(),
                            detail: format!(
                                "SCAN {}{}",
                                source.table,
                                source.index.map(|i| format!(" USING INDEX {i}")).unwrap_or_default()
                            ),
                        });
                    }
                }
                Err(error) => violations.push(PlanViolation {
                    sql: rec.sql.clone(),
                    caller: rec.caller.clone(),
                    attribution: rec.attribution.clone(),
                    table: "<explain_error>".to_owned(),
                    detail: format!("failed to resolve scan bytecode: {error}"),
                }),
            }
        }

        let (view_ctes, mut aliases) = referenced_view_context(&rec.sql, &views);
        for (alias, table) in table_aliases(&rec.sql) {
            aliases.insert(alias, table);
        }
        let mut ctes = cte_names(&rec.sql);
        ctes.extend(derived_table_aliases(&rec.sql));
        ctes.extend(view_ctes);

        for detail in steps {
            if detail.starts_with("SCAN ") && !detail.contains("USING AUTOMATIC") {
                continue;
            }
            if detail.contains("VIRTUAL TABLE") {
                continue;
            }
            let (raw_target, index_used) = if let Some(rest) = detail.strip_prefix("SCAN ") {
                let Some(target) = rest.split_whitespace().next() else {
                    continue;
                };
                if is_non_table_source(target) {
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
            } else if detail.contains("USING AUTOMATIC") {
                let Some(rest) = detail.strip_prefix("SEARCH ").or_else(|| detail.strip_prefix("SCAN ")) else {
                    continue;
                };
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
                && live_indexes.contains(idx)
            {
                continue;
            }
            let table = index_used
                .and_then(|idx| index_owners.get(idx).map(String::as_str))
                .or_else(|| aliases.get(raw_target).map(String::as_str))
                .unwrap_or(raw_target);
            if is_non_table_source(table) || ctes.contains(table) {
                continue;
            }
            if !base_tables.contains(table) {
                violations.push(PlanViolation {
                    sql: rec.sql.clone(),
                    caller: rec.caller.clone(),
                    attribution: rec.attribution.clone(),
                    table: table.to_owned(),
                    detail: format!("{detail} (unresolved target '{raw_target}')"),
                });
                continue;
            }
            if bounded.contains(table) {
                continue;
            }
            if config
                .allowlist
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE items (
                 id INTEGER PRIMARY KEY,
                 kind TEXT NOT NULL,
                 state TEXT NOT NULL,
                 body TEXT NOT NULL
             );
             CREATE INDEX items_kind_idx ON items(kind);
             CREATE INDEX items_open_live_idx ON items(id) WHERE state = 'open';
             CREATE INDEX items_history_idx ON items(kind, id) WHERE state = 'done';
             CREATE TABLE config (k TEXT PRIMARY KEY, v TEXT);
             CREATE TABLE coordinator_history_sessions (session_id TEXT PRIMARY KEY, started_at INTEGER);
             CREATE VIEW v_items AS
                 WITH live_ids AS (SELECT id FROM items WHERE state = 'open')
                 SELECT i.id, i.body FROM items i JOIN live_ids l ON l.id = i.id;
             CREATE VIEW v_other AS
                 WITH items AS (SELECT 1 AS id)
                 SELECT id FROM items;
             CREATE TABLE parent (id INTEGER PRIMARY KEY, ref_id INTEGER);
             CREATE TABLE child (id INTEGER PRIMARY KEY, other_id INTEGER);",
        )
        .unwrap();
        conn
    }

    fn rec(sql: &str) -> RecordedStatement {
        RecordedStatement {
            sql: sql.to_owned(),
            caller: "test.rs:1".to_owned(),
            attribution: "unit_test".to_owned(),
        }
    }

    #[test]
    fn reports_plain_aliased_comma_join_and_non_partial_index_scans() {
        let conn = test_conn();
        let cfg = PlanCheckConfig::default();

        // Plain scan
        let v = check_query_plans(&conn, &[rec("SELECT body FROM items")], &cfg);
        assert_eq!(v.len(), 1, "{v:#?}");
        assert_eq!(v[0].table, "items");

        let count = check_query_plans(&conn, &[rec("SELECT COUNT(*) FROM items")], &cfg);
        assert!(count.iter().any(|v| v.table == "items"), "{count:#?}");

        // Aliased scan
        let v = check_query_plans(&conn, &[rec("SELECT x.body FROM items AS x")], &cfg);
        assert_eq!(v.len(), 1, "{v:#?}");
        assert_eq!(v[0].table, "items");

        // Comma-join aliased scan
        let v = check_query_plans(
            &conn,
            &[rec("SELECT c.v FROM config c, items i WHERE c.k = i.kind")],
            &cfg,
        );
        assert!(v.iter().any(|x| x.table == "items"), "{v:#?}");

        // Non-partial index scan
        let v = check_query_plans(&conn, &[rec("SELECT kind FROM items INDEXED BY items_kind_idx")], &cfg);
        assert_eq!(v.len(), 1, "{v:#?}");
        assert_eq!(v[0].table, "items");
    }

    #[test]
    fn reports_scan_inside_view_and_scopes_view_ctes_to_used_views() {
        let conn = test_conn();
        let cfg = PlanCheckConfig::default();

        // Scan inside view using an alias declared in the view body
        let v = check_query_plans(&conn, &[rec("SELECT id FROM v_items")], &cfg);
        assert!(!v.is_empty(), "expected view scan violation");
        assert!(v.iter().all(|x| x.table == "items"), "{v:#?}");

        // Unused view `v_other` declares a CTE named `items`; that must NOT suppress
        // a scan of the real `items` table in a query that does not reference `v_other`.
        let v = check_query_plans(&conn, &[rec("SELECT body FROM items")], &cfg);
        assert_eq!(v.len(), 1, "{v:#?}");
        assert_eq!(v[0].table, "items");
    }

    #[test]
    fn rejects_unindexed_parameterized_query_and_allows_indexed() {
        let conn = test_conn();
        let cfg = PlanCheckConfig::default();

        let bad = check_query_plans(&conn, &[rec("SELECT body FROM items WHERE body = ?1")], &cfg);
        assert_eq!(bad.len(), 1, "{bad:#?}");
        assert_eq!(bad[0].table, "items");

        let good = check_query_plans(&conn, &[rec("SELECT body FROM items WHERE id = ?1")], &cfg);
        assert!(good.is_empty(), "{good:#?}");
    }

    #[test]
    fn rejects_historical_partial_index_and_allows_listed_live_subset_index() {
        let conn = test_conn();
        let sql = "SELECT kind FROM items INDEXED BY items_history_idx WHERE state = 'done'";

        // Without allowlist entry, historical partial index scan is rejected.
        let v = check_query_plans(&conn, &[rec(sql)], &PlanCheckConfig::default());
        assert_eq!(v.len(), 1, "{v:#?}");
        assert_eq!(v[0].table, "items");

        // Listed live-subset partial index passes.
        let live_cfg = PlanCheckConfig {
            live_subset_indexes: &[LiveSubsetIndex {
                name: "items_open_live_idx",
                reason: "Only open items remain in this index.",
            }],
            ..Default::default()
        };
        let live_sql = "SELECT id FROM items INDEXED BY items_open_live_idx WHERE state = 'open'";
        let v_live = check_query_plans(&conn, &[rec(live_sql)], &live_cfg);
        assert!(v_live.is_empty(), "{v_live:#?}");
        let update = check_query_plans(
            &conn,
            &[rec(
                "UPDATE items INDEXED BY items_open_live_idx SET body = 'changed' WHERE state = 'open'",
            )],
            &live_cfg,
        );
        assert!(update.is_empty(), "{update:#?}");
    }

    #[test]
    fn indexed_membership_null_check_does_not_scan_the_index() {
        let conn = test_conn();
        conn.execute_batch("CREATE TABLE keys (id TEXT PRIMARY KEY)").unwrap();
        let violations = check_query_plans(
            &conn,
            &[rec("UPDATE config SET v = NULL WHERE v NOT IN (SELECT id FROM keys)")],
            &PlanCheckConfig {
                bounded_tables: &["config"],
                ..Default::default()
            },
        );
        assert!(violations.is_empty(), "{violations:#?}");
    }

    #[test]
    fn rejects_non_partial_live_subset_configuration() {
        let conn = test_conn();
        let cfg = PlanCheckConfig {
            live_subset_indexes: &[LiveSubsetIndex {
                name: "items_kind_idx",
                reason: "Invalid full index",
            }],
            ..Default::default()
        };
        let violations = check_query_plans(&conn, &[], &cfg);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].detail.contains("has no WHERE clause"));
    }

    #[test]
    fn resolves_materialized_cte_in_multiline_view() {
        let conn = test_conn();
        conn.execute_batch(
            "CREATE VIEW multiline AS\nWITH cte AS MATERIALIZED (SELECT id FROM items WHERE id = 1) SELECT * FROM cte;",
        )
        .unwrap();
        assert!(load_views(&conn).unwrap()["multiline"].ctes.contains("cte"));
        let violations = check_query_plans(&conn, &[rec("SELECT * FROM multiline")], &PlanCheckConfig::default());
        assert!(violations.is_empty(), "{violations:#?}");
    }

    #[test]
    fn reused_recursive_view_alias_does_not_hide_or_invent_stored_scans() {
        let conn = test_conn();
        conn.execute_batch(
            "CREATE VIEW recursive_alias AS
             WITH RECURSIVE reach(id) AS (SELECT 1 UNION ALL SELECT r.id + 1 FROM reach r WHERE r.id < 3)
             SELECT id FROM reach;
             CREATE VIEW stored_alias AS SELECT r.body FROM items r WHERE r.id = 1;",
        )
        .unwrap();
        let safe = check_query_plans(
            &conn,
            &[rec("SELECT * FROM recursive_alias CROSS JOIN stored_alias")],
            &PlanCheckConfig::default(),
        );
        assert!(safe.is_empty(), "{safe:#?}");
        let unsafe_plan = check_query_plans(
            &conn,
            &[rec("SELECT * FROM recursive_alias CROSS JOIN items r")],
            &PlanCheckConfig::default(),
        );
        assert!(unsafe_plan.iter().any(|v| v.table == "items"), "{unsafe_plan:#?}");
    }

    #[test]
    fn cte_named_like_a_real_table_cannot_exempt_its_full_index_scan() {
        let conn = test_conn();
        let violations = check_query_plans(
            &conn,
            &[rec(
                "WITH items AS (SELECT 1) SELECT kind FROM main.items INDEXED BY items_kind_idx",
            )],
            &PlanCheckConfig::default(),
        );
        assert!(violations.iter().any(|v| v.table == "items"), "{violations:#?}");
    }

    #[test]
    fn indexed_minimum_inside_materialized_cte_is_a_search() {
        let conn = test_conn();
        let violations = check_query_plans(
            &conn,
            &[rec(
                "WITH first AS MATERIALIZED (SELECT MIN(id) AS id FROM items) SELECT * FROM first",
            )],
            &PlanCheckConfig::default(),
        );
        assert!(violations.is_empty(), "{violations:#?}");
    }

    #[test]
    fn rejects_retained_coordinator_sessions_and_automatic_index() {
        let conn = test_conn();
        let cfg = PlanCheckConfig::default();

        let retained = check_query_plans(
            &conn,
            &[rec(
                "SELECT session_id FROM coordinator_history_sessions ORDER BY started_at",
            )],
            &cfg,
        );
        assert_eq!(retained.len(), 1, "{retained:#?}");
        assert_eq!(retained[0].table, "coordinator_history_sessions");

        let auto_idx = check_query_plans(
            &conn,
            &[rec("SELECT p.id FROM parent p JOIN child c ON c.other_id = p.ref_id")],
            &cfg,
        );
        assert!(
            auto_idx.iter().any(|x| x.detail.contains("USING AUTOMATIC")),
            "expected USING AUTOMATIC violation, got {auto_idx:#?}"
        );
    }

    #[test]
    fn reports_unpreparable_statement_as_violation() {
        let conn = test_conn();
        let v = check_query_plans(
            &conn,
            &[rec("SELECT nope FROM nonexistent_table WHERE x = ?1")],
            &PlanCheckConfig::default(),
        );
        assert_eq!(v.len(), 1, "{v:#?}");
        assert_eq!(v[0].caller, "test.rs:1");
        assert!(v[0].detail.contains("failed to prepare"), "{v:#?}");
    }

    #[test]
    fn allows_bounded_table_indexed_search_and_matching_exception() {
        let conn = test_conn();
        let cfg = PlanCheckConfig {
            bounded_tables: &["config"],
            allowlist: &[PlanException {
                sql_contains: "FROM items WHERE body = 'allowed'",
                table: "items",
                reason: "Unit test exception.",
            }],
            ..Default::default()
        };

        let v = check_query_plans(
            &conn,
            &[
                rec("SELECT v FROM config"),
                rec("SELECT id FROM items WHERE kind = ?1"),
                rec("SELECT body FROM items WHERE body = 'allowed'"),
            ],
            &cfg,
        );
        assert!(v.is_empty(), "{v:#?}");
    }
}
