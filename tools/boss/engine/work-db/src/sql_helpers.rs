//! Shared SQL mapping helpers: a mapper generator that keeps a column list
//! and the struct literal reading it in one place, a dynamic `UPDATE`
//! builder, and one-statement read helpers on [`WorkDb`].

use super::*;
use rusqlite::ToSql;

/// Declares a row mapper together with the column list it reads, so the two
/// cannot drift apart.
///
/// ```ignore
/// sql_table_mapper! {
///     const SELECT_HOST from "hosts";
///     fn map_host -> Host { id, label: nonempty, enabled: flag }
/// }
/// ```
///
/// Each listed name is both a column and a field of the mapped struct, read
/// in the order written. The mapper expands to a plain struct literal, so a
/// field added to the struct and not listed here fails to compile.
///
/// Constants (one or more, all built from the same list):
/// - `const NAME from "table";` is `SELECT a, b FROM table`.
/// - `const NAME columns;` is `a, b`.
/// - `const NAME columns "t.";` is `t.a, t.b`.
///
/// A field reads with `row.get` unless it names a decoder:
/// - `nonempty`: an optional string, with `''` read as `None`.
/// - `flag`: an integer, true when non-zero.
/// - `parsed`: a string parsed with [`parse_text_column`].
/// - `(callable)`: any `fn(&Row<'_>, usize) -> rusqlite::Result<T>`, given
///   the row and the column's index.
///
/// Fields that are not columns follow in a second block with their values:
/// `fn map -> T { id, name } else { derived: None }`.
macro_rules! sql_table_mapper {
    (@item [$($consts:tt)*]
        $(#[$meta:meta])* $vis:vis const $name:ident $kind:ident $($arg:literal)?;
        $($rest:tt)+
    ) => {
        $crate::sql_helpers::sql_table_mapper!(
            @item [$($consts)* { [$(#[$meta])*] ($vis) $name $kind [$($arg)?] }] $($rest)+
        );
    };
    (@item [$({ [$(#[$const_meta:meta])*] ($const_vis:vis) $const_name:ident $kind:ident $arg:tt })+]
        $(#[$fn_meta:meta])*
        $fn_vis:vis fn $map:ident -> $ty:ident $columns:tt
        $(else $extras:tt)?
    ) => {
        $(
            $(#[$const_meta])*
            $const_vis const $const_name: &str = $crate::sql_helpers::sql_table_mapper!(@list $kind $arg $columns);
        )+
        $crate::sql_helpers::sql_table_mapper!(@map [$(#[$fn_meta])*] $fn_vis fn $map -> $ty $columns $($extras)?);
    };
    (@list from [$table:literal] { $first:ident $(: $first_decode:tt)? $(, $rest:ident $(: $rest_decode:tt)?)* $(,)? }) => {
        concat!("SELECT ", stringify!($first), $(", ", stringify!($rest),)* " FROM ", $table)
    };
    (@list columns [] { $first:ident $(: $first_decode:tt)? $(, $rest:ident $(: $rest_decode:tt)?)* $(,)? }) => {
        concat!(stringify!($first), $(", ", stringify!($rest),)*)
    };
    (@list columns [$prefix:literal] { $first:ident $(: $first_decode:tt)? $(, $rest:ident $(: $rest_decode:tt)?)* $(,)? }) => {
        concat!($prefix, stringify!($first), $(", ", $prefix, stringify!($rest),)*)
    };
    (@map [$(#[$fn_meta:meta])*] $fn_vis:vis fn $map:ident -> $ty:ident
        { $($field:ident $(: $decode:tt)?),+ $(,)? }
        $({ $($extra:ident: $value:expr),* $(,)? })?
    ) => {
        $(#[$fn_meta])*
        $fn_vis fn $map(row: &rusqlite::Row<'_>) -> rusqlite::Result<$ty> {
            let mut next = 0usize..;
            Ok($ty {
                $($field: $crate::sql_helpers::sql_table_mapper!(@read row next $($decode)?),)+
                $($($extra: $value,)*)?
            })
        }
    };
    (@index $next:ident) => {
        $next.next().unwrap_or(usize::MAX)
    };
    (@read $row:ident $next:ident) => {
        $row.get($crate::sql_helpers::sql_table_mapper!(@index $next))?
    };
    (@read $row:ident $next:ident nonempty) => {
        $row.get::<_, Option<String>>($crate::sql_helpers::sql_table_mapper!(@index $next))?
            .filter(|value| !value.is_empty())
    };
    (@read $row:ident $next:ident flag) => {
        $row.get::<_, i64>($crate::sql_helpers::sql_table_mapper!(@index $next))? != 0
    };
    (@read $row:ident $next:ident parsed) => {{
        let index = $crate::sql_helpers::sql_table_mapper!(@index $next);
        $crate::mappers::parse_text_column(index, &$row.get::<_, String>(index)?)?
    }};
    (@read $row:ident $next:ident ($decode:expr)) => {
        $decode($row, $crate::sql_helpers::sql_table_mapper!(@index $next))?
    };
    ($($input:tt)+) => {
        $crate::sql_helpers::sql_table_mapper!(@item [] $($input)+);
    };
}
pub(crate) use sql_table_mapper;

/// A dynamic `UPDATE <table> SET ... WHERE <column> = ?`, built one assignment
/// at a time so a patch writes only the columns it carries.
pub(crate) struct UpdateBuilder {
    table: &'static str,
    sets: Vec<String>,
    params: Vec<Box<dyn ToSql>>,
}

impl UpdateBuilder {
    pub(crate) fn new(table: &'static str) -> Self {
        Self {
            table,
            sets: Vec::new(),
            params: Vec::new(),
        }
    }

    /// Assigns `value` to `column`.
    pub(crate) fn set(mut self, column: &str, value: impl ToSql + 'static) -> Self {
        self.params.push(Box::new(value));
        self.sets.push(format!("{column} = ?{}", self.params.len()));
        self
    }

    /// Assigns `value` to `column` when it is `Some`; `None` leaves the
    /// column untouched.
    pub(crate) fn set_opt(self, column: &str, value: Option<impl ToSql + 'static>) -> Self {
        match value {
            Some(value) => self.set(column, value),
            None => self,
        }
    }

    /// Runs the update against the rows whose `column` equals `value` and
    /// returns how many changed.
    pub(crate) fn execute_where_eq(
        self,
        conn: &Connection,
        column: &str,
        value: impl ToSql,
    ) -> rusqlite::Result<usize> {
        let sql = format!(
            "UPDATE {} SET {} WHERE {column} = ?{}",
            self.table,
            self.sets.join(", "),
            self.params.len() + 1
        );
        let params = self.params.iter().map(AsRef::as_ref).chain([&value as &dyn ToSql]);
        conn.execute(&sql, rusqlite::params_from_iter(params))
    }
}

// Not instrumented: `#[work_db_boundary::instrument]` wraps a body in a
// closure, which would stop `track_caller` forwarding the caller's location
// to `connect`.
impl WorkDb {
    /// Runs one `SELECT` on the shared connection and maps every row.
    ///
    /// Takes the connection itself, so it must not be called while the caller
    /// already holds one, and two calls are not one consistent read.
    #[track_caller]
    pub(crate) fn query_vec<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params, map)?;
        collect_rows(rows)
    }

    /// Runs one `SELECT` on the shared connection and maps its first row, or
    /// returns `None` when it has none. The same connection rule as
    /// [`Self::query_vec`] applies.
    #[track_caller]
    pub(crate) fn query_opt<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        map: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Option<T>> {
        let conn = self.connect()?;
        conn.query_row(sql, params, map).optional().map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Sample {
        id: String,
        label: Option<String>,
        enabled: bool,
        kind: u32,
        doubled: i64,
        derived: Option<String>,
    }

    fn doubled(row: &Row<'_>, index: usize) -> rusqlite::Result<i64> {
        Ok(row.get::<_, i64>(index)? * 2)
    }

    sql_table_mapper! {
        const SELECT_SAMPLE from "samples";
        const SAMPLE_COLUMNS columns;
        const SAMPLE_COLUMNS_ALIASED columns "s.";
        fn map_sample -> Sample { id, label: nonempty, enabled: flag, kind: parsed, doubled: (doubled) }
        else { derived: None }
    }

    fn sample_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE samples (doubled INTEGER, kind TEXT, enabled INTEGER, label TEXT, id TEXT PRIMARY KEY);
             INSERT INTO samples VALUES (21, '7', 1, '', 'a'), (4, '9', 0, 'named', 'b');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn mapper_reads_each_listed_column_into_its_field() {
        let conn = sample_db();
        assert_eq!(SELECT_SAMPLE, "SELECT id, label, enabled, kind, doubled FROM samples");
        assert_eq!(SAMPLE_COLUMNS, "id, label, enabled, kind, doubled");
        assert_eq!(SAMPLE_COLUMNS_ALIASED, "s.id, s.label, s.enabled, s.kind, s.doubled");

        let mut stmt = conn.prepare(&format!("{SELECT_SAMPLE} ORDER BY id")).unwrap();
        let rows = collect_rows(stmt.query_map([], map_sample).unwrap()).unwrap();
        assert_eq!(
            rows,
            vec![
                Sample {
                    id: "a".into(),
                    label: None,
                    enabled: true,
                    kind: 7,
                    doubled: 42,
                    derived: None
                },
                Sample {
                    id: "b".into(),
                    label: Some("named".into()),
                    enabled: false,
                    kind: 9,
                    doubled: 8,
                    derived: None
                },
            ]
        );

        let aliased = format!("SELECT {SAMPLE_COLUMNS_ALIASED} FROM samples s WHERE s.id = 'b'");
        assert_eq!(conn.query_row(&aliased, [], map_sample).unwrap(), rows[1]);
    }

    #[test]
    fn parsed_decoder_reports_the_offending_column() {
        let conn = sample_db();
        conn.execute("UPDATE samples SET kind = 'not a number' WHERE id = 'a'", [])
            .unwrap();
        let error = conn
            .query_row(&format!("{SELECT_SAMPLE} WHERE id = 'a'"), [], map_sample)
            .unwrap_err();
        assert!(
            matches!(error, rusqlite::Error::FromSqlConversionFailure(3, _, _)),
            "{error:?}"
        );
    }

    #[test]
    fn update_builder_writes_only_the_columns_it_was_given() {
        let conn = sample_db();
        let changed = UpdateBuilder::new("samples")
            .set("enabled", 1)
            .set_opt("label", None::<String>)
            .set_opt("kind", Some("12".to_owned()))
            .execute_where_eq(&conn, "id", "b")
            .unwrap();
        assert_eq!(changed, 1);

        let read = |id: &str| {
            conn.query_row(&format!("{SELECT_SAMPLE} WHERE id = ?1"), [id], map_sample)
                .unwrap()
        };
        let updated = read("b");
        assert_eq!(
            (updated.enabled, updated.label.as_deref(), updated.kind),
            (true, Some("named"), 12)
        );
        assert_eq!(read("a").kind, 7, "a row the WHERE does not name is untouched");

        let missing = UpdateBuilder::new("samples")
            .set("enabled", 0)
            .execute_where_eq(&conn, "id", "absent")
            .unwrap();
        assert_eq!(missing, 0);
    }
}
