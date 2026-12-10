# `boss-work-db` conventions

## Adding a schema migration

Add a single new file at `tools/boss/engine/work-db/src/migrations/<YYYYMMDD_HHMM_short_snake_name>.rs` using a unique UTC timestamp id. The Bazel `generated_migrations` genrule (and `build.rs` fallback) globs `src/migrations/*.rs`, wraps each file in its own module, and collects `MIGRATION` automatically — **do not edit `schema_migration_registry.rs`, `schema_migration_tests.rs`, `schema_init.rs`, or `BUILD.bazel`**.

1. **Filename and `MigrationSpec.id` must match.** Name the file `<id>.rs` (for example `src/migrations/20261210_1430_example_column.rs`) and export `pub(super) const MIGRATION: super::MigrationSpec` with the identical `id`. Startup validation and unit tests fail if the filename stem and `MIGRATION.id` differ, if the id is malformed, or if two migrations share an id.
2. **Co-locate the upgrade test in the same migration file.** Put the migration's `#[cfg(test)] mod tests` right inside `src/migrations/<id>.rs` (or in the feature's own domain module when testing domain queries alongside upgrade behavior). Never append per-migration tests to `schema_migration_registry.rs`, `schema_migration_tests.rs`, or `schema_init.rs`.
3. **Domain logic.** Small SQL migrations can live directly in `src/migrations/<id>.rs`. Larger transformations or shared schema helpers can live in the feature's domain module (`src/<feature>.rs`, with at most its `mod <feature>;` line in `src/lib.rs`) and be referenced via `apply: crate::<feature>::migrate`.
4. **Parallel PR independence.** Concurrent migrations must not depend on each other's tables, columns, or transformed data. If a migration depends on another open PR's schema change, wait for that PR to merge first.
5. **Pre-cutover entries are sealed.** `frozen_historical()` in `schema_migration_registry.rs` and the pre-cutover expected recipe in `schema_init.rs::floor_tests` are closed to new entries and locked by `frozen_historical_registry_is_closed`. Remaining pre-cutover named entries stay sealed there unless extracted into `src/migrations/<id>.rs` in dedicated cleanup batches.

Minimal template (`src/migrations/20261210_1430_example_column.rs`):

```rust
use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION: super::MigrationSpec = super::MigrationSpec {
    id: "20261210_1430_example_column",
    apply: migrate,
};

fn migrate(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "tasks", "example_column")? {
        conn.execute_batch("ALTER TABLE tasks ADD COLUMN example_column TEXT")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::schema_init::table_has_column;

    #[test]
    fn example_column_migration_adds_column_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        let path = db.path().to_path_buf();
        {
            let conn = db.connect().unwrap();
            conn.execute_batch(
                "ALTER TABLE tasks DROP COLUMN example_column;
                 DELETE FROM schema_migrations WHERE id = '20261210_1430_example_column';",
            )
            .unwrap();
            assert!(!table_has_column(&conn, "tasks", "example_column").unwrap());
        }
        drop(db);

        let upgraded = crate::WorkDb::open(path).unwrap();
        let conn = upgraded.connect().unwrap();
        assert!(table_has_column(&conn, "tasks", "example_column").unwrap());
        drop(dir);
    }
}
```
