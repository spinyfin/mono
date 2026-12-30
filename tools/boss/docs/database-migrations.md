# Engine database migrations

Engine startup owns migration execution in `tools/boss/engine/work-db/src/schema_init.rs`. It takes one `BEGIN IMMEDIATE` transaction covering baseline creation, every pending migration, and required local-host data. An error rolls the whole transaction back. CLI inspection and direct attachment do not run migrations.

## Adding a migration

Add a separate `Migration` entry in `tools/boss/engine/work-db/src/schema_migration_registry.rs`, with a unique `YYYYMMDD_HHMM_short_snake_name` id using UTC. The descriptive suffix distinguishes migrations authored in the same minute. Put substantial SQL or Rust transformation logic in its own file or the existing owning module, then call it from the entry. Do not edit a shared version counter, renumber existing entries, or modify a shipped migration's id or behavior.

The runner sorts entries by id, independently of their source order, and applies every known id absent from `schema_migrations`. An earlier timestamp that merges later is still applied; this is set membership, not a high-water mark. Duplicate registry ids fail startup before any migration runs. Keep the registry array in name order: the frozen `00000000_0000_vNNN_*` block first in version order, then named entries by the suffix after `YYYYMMDD_HHMM_` (a test fails if it is unsorted) so new entries insert next to their neighbours rather than at a shared end-of-list line.

**Migrations from parallel PRs must not depend on one another.** They must work regardless of which PR is deployed first. If one migration needs another migration's tables, columns, or transformed data, wait for that PR to merge, rebase, then author the dependent migration with a later UTC id. Chronological sorting cannot substitute for that sequencing rule.

## Applied history and compatibility

`schema_migrations(id TEXT PRIMARY KEY NOT NULL, applied_at TEXT NOT NULL)` records successful migrations with UTC timestamps. The timestamp records application or bootstrap time, not the original deployment time of historical changes. A database containing any applied id unknown to the binary refuses startup with the unknown ids and an instruction to upgrade the engine. Unknown entries are never ignored or deleted automatically.

The compatibility floor is Boss 1.0.1550 (commit `1ac2bb0c`, 2026-12-21, public PR 5319). An existing database is refused before anything is written, with a message naming that release to install first, if it has no `schema_migrations` table or if that table lacks any migration id shipped in that release. Membership uses the list of ids in that release's registry (`schema_floor.rs`), not a timestamp comparison: a migration with an earlier timestamp can merge later. Fresh databases install that released baseline, record every floor id as applied without running those migrations, and then run only later migrations. The refusal does not apply to an empty database.

The missing-id refusal has a kill switch, the engine feature flag `db_schema_floor_check`, which is on by default. The engine reads it once at startup and a refusal stops startup, so `bossctl flags set` and the app's flags pane (both go through the running engine) cannot turn it off after a refusal. With the engine down, add this line to `feature-flags.toml` in the same directory as the database (normally the Boss state root), creating the file if needed, then restart:

```toml
db_schema_floor_check = false
```

With the flag off, a ledger missing a floor id has its pending migrations run. Floor migrations (`SQUASHED` in the registry) are only recorded, so nothing upgrades such a database from below the floor. A database with no `schema_migrations` table is still refused.

Frozen ids `00000000_0000_vNNN_name` stay in the registry so an up-to-date database opens normally. They preserve the integer order: versions 1–32 identify the earlier 1.0.707 squash (their apply functions are no-ops), version 57 had no separate schema step, and the rest cover the historical upgrade operations through version 60. Every id from the 1.0.1550 floor or earlier is listed in `SQUASHED`: its function is deleted and applying it does nothing, because the schema baseline already holds the result. New migrations never extend the integer history. There is no integer-version bootstrap: a database without a ledger is below the floor.

Downgrading to an older engine requires restoring a compatible database backup along with the older binary. A database last written by a binary older than 1.0.1550 must be opened with 1.0.1550 (or any later release that still upgrades from that floor) before this binary will accept it.

## Validation

Run `bazel build //tools/boss/engine/core:engine_lib` and `bazel test //tools/boss/engine/...`, followed by `checkleft run`. Migration tests cover fresh creation, the 1.0.1550 released-schema golden, refusal of databases below the 1.0.1550 floor, upgrades from a ledger that contains exactly that release's ids, independent migration order, earlier ids arriving later, duplicate and unknown ids, and transaction rollback.

Named-era upgrade fixtures should remove only the specific migration ids whose effects they undo, and only ids newer than the 1.0.1550 floor: deleting a floor id, or dropping the ledger, makes the database unsupported. Keep the released baseline golden independent of the implementation under test.
