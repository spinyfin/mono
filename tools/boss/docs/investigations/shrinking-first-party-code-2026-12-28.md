# Shrinking first-party code in `spinyfin/mono`

- **Date:** 2026-12-28
- **Source snapshots:** `612bc92396de659cdacb4d3fea80925bc4d281a0` (2026-09-28, `mono#3042`) to `ed48d6b493f2a26ba71584d8f925fe40656c8b49` (2026-12-28, `mono#5655`)
- **Primary scope:** `tools/boss`, followed by `lib/rust`, `tools/cube`, `tools/checkleft`, and Swift in `tools/boss/app-macos` and `tools/boss/app-ios`
- **Out of scope:** choosing which tests to delete, and removing feature flags along with the code gated behind them (tracked in separate efforts)
- **Related investigations:** [token-consumption-reduction-2026-11-19.md](token-consumption-reduction-2026-11-19.md), [automation-duplicate-work-2026-07-14.md](automation-duplicate-work-2026-07-14.md), [boss-lib-recompile-cost-2026-12-26.md](boss-lib-recompile-cost-2026-12-26.md)

Between 2026-09-28 and 2026-12-28, `tools/boss` grew from 595,159 to 1,903,153 physical lines of Rust (and monorepo-wide Rust from 709,483 to 2,112,269 lines across 223 workspace crates), while Swift grew from 93,275 to 323,593 lines (`measured`). This document audits where that growth came from, measures dead code, structural repetition, third-party crate replacements, and low-leverage feature footprints, and ranks single-PR reductions by lines removed against risk and review effort.

## Verdict

- **Cleanup without feature cuts realistically removes 50,000–62,000 lines (`sampled`), which is sobering against a 2.11M-line Rust / 324k-line Swift baseline.** Without deleting active tests, stripping feature-flagged code, or retiring shipped features, the realistic ceiling across dead code, migration baseline compaction, structural deduplication, and third-party crate swaps is **48,000–59,000 Rust lines** (~5–6% of production Rust, ~2.5–3% of total Rust) plus **~2,300 dead Swift lines** and **10–14 fewer workspace micro-crates**.
- **Two structural refactors and one baseline squash deliver two-thirds of all non-feature savings:**
  1. **Advancing `work-db`'s schema compatibility floor** from Boss `1.0.707` (integer schema 32) to a December 2026 ledger cutoff removes **15,000–19,000 lines** (`sampled` from 26,731 `measured` migration/upgrade lines).
  2. **Replacing untyped 7-layer JSON RPC plumbing with a single declarative `define_rpcs!` table** across `protocol`, `engine/app`, `cli`, and `bossctl` removes **9,500–11,500 lines** (`sampled` across 281 `measured` server handlers and 240 `measured` client call sites) with zero wire change.
  3. **Declarative row-mapper, column-list, and query/transaction helpers in `work-db`** remove **7,350–8,950 production lines** (`sampled` across 109 `measured` row mappers and 1,665 `measured` query/wrapper sites) while preserving compile-time struct-literal field checking.
- **Verified dead code accounts for 13,500–16,500 removable lines (`measured` + `sampled`).** Highlights include the orphaned `blocked-pr-diagnosis` crate (1,649 lines, `measured`), unshipped Boothby groundskeeper storage (1,847 lines, `measured`), broken `checkleft_package` + unbuilt examples (1,143 lines, `measured`), unimplemented/deprecated `cube` stacked-change and PR subcommands (~1,900 lines, `measured`), dead JSON/gRPC/spoke RPC variants (~1,800 lines, `sampled`), 300+ zero-production-caller `pub` items hidden from `rustc`'s `dead_code` lint (~3,200 lines, `sampled`), and dead `app-macos` views/fetchers (~2,300 lines, `measured`).
- **Third-party crates are a small lever (~1,100–1,600 lines, `sampled`).** Boss already relies on `rusqlite`, `tonic`, `prost`, `reqwest`, `clap`, `serde`, `bon`, `tree-sitter`, and `wasmtime`. Heavy database crates (`sqlx`, `diesel`, `sea-query`, `serde_rusqlite`) would regress remote Bazel hermeticity, compile times, or compile-time column checks for negligible line savings. The best wins come from crates **already compiled in `Cargo.lock`** (`axum`/`hyper`, `jiff`/`chrono`, `hashlink`, `tokio-util`, `pulldown-cmark`, `shlex`) at zero build-time cost.
- **Reaching a 150,000–300,000+ line reduction requires product scope decisions (Section 5) plus the separate test and feature-flag efforts.** Five areas alone — the 0%-traffic `kiro` driver (~23.7k lines), cost/usage/quota/experiment reporting (99.7k lines), unused-in-`mono` `checkleft` checks and check-run uploader (9.6k lines), `app-macos`'s parallel untyped JSON IPC stack vs. `protocol-client` gRPC (14.9k Swift + overlap with 59.8k `protocol`), and personal non-Boss tools (`hood` + `broker-robinhood`, 3.5k lines) — hold **>150,000 lines (`measured`)**.
- **Keep the hourly duplicate-code automation paused.** Small hourly helper-extraction PRs cost ~30M tokens and a full CI/review/merge-queue cycle each while producing near-zero (or net-positive) line deltas and merge-conflict collisions. Replace hourly micro-dedup with a **weekly net-negative consolidation pass** gated on removing **≥500 net lines** per PR and tracked by a **prod-code-per-crate ratchet**.

## Method and epistemic labels

Every quantitative claim carries one of three labels:

| Label      | Meaning                                                                                                                                                                                                                                                                              |
| ---------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `measured` | Exact count from full-tree file reconstruction (`jj diff --from 612bc92396de --to ed48d6b493f2`), Rust module-graph + brace-balanced `#[cfg(test)]` lexing, `BUILD.bazel`/`Cargo.toml` reverse-dependency traversal, or exhaustive `rg` verification across all 7,636 tracked files. |
| `sampled`  | Exact count of target sites (`measured` denominator) multiplied by per-site line delta verified on concrete worked examples in real repository files.                                                                                                                                |
| `guessed`  | Order-of-magnitude judgment where variation across call sites prevents a uniform per-site sample.                                                                                                                                                                                    |

**Baseline reconciliation (`measured`):** On `2026-09-28` (`612bc92396de`), `tools/boss` contained **595,159** physical `.rs` lines (repo-wide: **709,483**) and **93,275** physical `.swift` lines. On `2026-12-28` (`ed48d6b493f2`), `tools/boss` contains **1,903,153** physical `.rs` lines (repo-wide: **2,112,269** across 4,193 `.rs` files in 223 workspace crates), and Swift contains **306,117** lines under `tools/boss` (**323,593** repo-wide including `lib/swift/diff-viewer`). Depending on whether test-support crates (`*-test-support`, `*-fixtures`, `test-git`, `test-process`) and `src/app/test_api/` are bucketed as production or test, `tools/boss` splits as **850,256–880,046 production** and **1,023,107–1,052,897 test** lines (`measured`), matching the 861k / 1,041k baseline.

---

## 1. Where did 1.3 million lines come from?

Across the 91-day window (`2026-09-28` → `2026-12-28`), **2,497 commits (`measured`)** merged to `main` (~27.4 PRs/day). Workspace crates expanded from **91 to 223 (`measured`)**, driven both by new subsystems and by the November–December crate-split project that extracted dozens of crates out of the old 425,108-line monolithic `tools/boss/engine/core` (`measured`).

### 1.1 Growth by area and subsystem (`measured`)

Because `work-db`, `app`, `completion`, `merge-poller`, `execution-runner`, and `dispatch` lived inside `tools/boss/engine/core` on `2026-09-28`, raw per-crate diffs make extracted crates look 100% new while making `engine/core` appear to shrink from 425k to 293k. Grouping crates by logical area neutralizes the crate-split movement:

| Area / Subsystem                                                                                                                    | 2026-09-28 Total | 2026-12-28 Prod | 2026-12-28 Test | 2026-12-28 Total |  91-Day Growth | Share of Growth |
| ----------------------------------------------------------------------------------------------------------------------------------- | ---------------: | --------------: | --------------: | ---------------: | -------------: | --------------: |
| **`tools/boss` Rust subtotal**                                                                                                      |      **595,159** |     **850,256** |   **1,052,897** |    **1,903,153** | **+1,307,994** |       **93.2%** |
| — Engine core, `work-db`, `app`, review/merge/completion, coordinator, spoke, cost (`tools/boss/engine/*` excl. `driver`)           |          453,167 |         707,219 |         932,377 |        1,639,596 |     +1,186,429 |           84.6% |
| — Agent drivers & harness crates (`engine/driver`, `acp_client`, `agent-host`, `codex*`, `claude_client`, `tmux`)                   |           34,311 |          56,951 |          62,487 |          119,438 |        +85,127 |            6.1% |
| — Protocol & client transport (`protocol*`, `client`)                                                                               |           26,812 |          46,969 |          22,318 |           69,287 |        +42,475 |            3.0% |
| — CLIs (`cli`, `bossctl*`, `capture-client`, `cli-capture`, `event-shim`, `spoke-package`)                                          |           38,769 |          54,675 |          42,601 |           97,276 |        +58,507 |            4.2% |
| _(Note: minor standalone `tools/boss/_` leaf crates shifted into engine subtrees above account for the remaining baseline offset)\* |           42,100 |               — |               — |                — |        -64,544 |           -4.6% |
| **`tools/cube` (`cube` + `index-gc`)**                                                                                              |       **35,415** |      **32,898** |      **46,934** |       **79,832** |    **+44,417** |        **3.2%** |
| **`tools/checkleft` (core + SDK + 10 WASM check crates)**                                                                           |       **64,796** |      **36,918** |      **43,158** |       **80,076** |    **+15,280** |        **1.1%** |
| **Other `tools/*` (`capture-service` +11.4k, `release` +10.2k, `repobin` +5.7k, `r2-client` +1.2k, `hood`, `changelog`)**           |       **11,375** |      **21,022** |      **19,662** |       **40,684** |    **+29,309** |        **2.1%** |
| **Shared `lib/rust/*` (7 crates)**                                                                                                  |        **2,738** |       **4,564** |       **3,560** |        **8,124** |     **+5,386** |        **0.4%** |
| **Misc (`lib/swift` Rust fixture, `third_party/patches`)**                                                                          |            **0** |          **26** |         **398** |          **400** |       **+400** |       **<0.1%** |
| **Monorepo Rust Total**                                                                                                             |      **709,483** |     **945,684** |   **1,166,585** |    **2,112,269** | **+1,402,786** |      **100.0%** |
| **Swift Total (`app-macos` 290.6k, `lib/swift` 16.9k, `app-ios` 12.8k, `docs`/other 3.3k)**                                         |       **93,275** |     **187,075** |     **136,518** |      **323,593** |   **+230,318** |               — |

Within `tools/boss` on `2026-12-28`, the current 1.90M lines cluster into ten measured functional slices (`measured`):

1. **Core engine, `app` RPC dispatch, routing & flags:** 435,542 lines (165,660 prod / 269,882 test)
2. **`work-db`, schema migrations, ledger & `storage-values`:** 431,324 lines (203,973 prod / 227,351 test — `work-db` alone is 459,233 lines when including its domain subtrees)
3. **Coordinator chat, threads, structured handoff & ACP:** 191,607 lines (76,287 prod / 115,320 test)
4. **Execution runner, completion & structured proposals:** 164,136 lines (62,508 prod / 101,628 test)
5. **Agent drivers (`kiro`, `agy`, `codex`, `grok`, `opencode`, `claude`), homes & tmux:** 155,969 lines (71,672 prod / 84,297 test, plus 9,045 embedded Python lines and 8,865 JS/TS ACP adapter lines)
6. **PR review, `merge-poller`, Trunk queue & deterministic conflict resolution:** 125,672 lines (55,013 prod / 70,659 test)
7. **CLIs (`boss`, `bossctl`, `bossctl-offline`) & screenshot capture client/engine:** 90,523 lines (51,826 prod / 38,697 test)
8. **Distributed hub-and-spoke fleet & remote host execution (17 crates):** 84,099 lines (38,915 prod / 45,184 test)
9. **Protocol wire types & `client-grpc` phone/remote server:** 70,662 lines (47,044 prod / 23,618 test)
10. **Cost, usage, pricing, quota calibration & experiment reporting:** 58,426 lines (28,244 prod / 30,182 test)

### 1.2 Growth by kind (`measured` + `sampled`)

Decomposing the **+1,307,994-line Rust increase inside `tools/boss`** (and **+1,402,786 repo-wide**) by code kind reveals why the repository tripled in three months:

| Kind of Line (`tools/boss` Rust, 2026-09-28 → 2026-12-28)                                                                                                                                                              |   91-Day Delta | Share of +1.31M | Epistemic Label & Basis                                                                                                                                                                                                                                     |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------: | --------------: | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **1. Test executable code** (`tests/`, `*_tests/`, `#[cfg(test)]`)                                                                                                                                                     |   **+683,000** |       **52.2%** | `measured` (`+686,536` including `*-test-support`; test-to-prod ratio rose from 1.03× to 1.24×)                                                                                                                                                             |
| **2. Test blank lines & test comments**                                                                                                                                                                                |    **+64,845** |        **5.0%** | `measured` (`+42,980` blank + `+21,865` comments in test blocks)                                                                                                                                                                                            |
| **3. Test-support & fixture crates / golden `.rs` modules**                                                                                                                                                            |     **+3,536** |        **0.3%** | `measured` (`*-test-support`, `*-fixtures`, `test-git`, `test-process`; note: an additional **>21 MB** of non-Rust `.jsonl`/`.json`/`.txt` fixtures landed under `docs/evaluations/` and `auto-merge-policy/fixtures/`)                                     |
| **4. Production comments & docstrings (`//`, `///`, `//!`)**                                                                                                                                                           |    **+64,895** |        **5.0%** | `measured` (grew from 92,643 to 157,538 lines; 18.5% of all production lines are prose comments explaining invariants and historical incidents)                                                                                                             |
| **5. Production blank lines**                                                                                                                                                                                          |    **+31,768** |        **2.4%** | `measured` (grew from 16,044 to 47,812 lines)                                                                                                                                                                                                               |
| **6. Generated-style boilerplate** (hand-written SQL/row mappers/`WorkDb` `&self` wrappers, 7-layer `FrontendRequest`/`FrontendEvent`/contract plumbing, `bon`/proto conversions, 132-crate split boundary re-exports) |    **+92,000** |        **7.0%** | `sampled` (`+26,652` `measured` in wire/proto/gRPC layers + `~38,000` `measured` in `work-db` wrappers/mappers/overload ladders/re-exports + `~27,000` `sampled` across `app` handler unpacking, `cli`/`bossctl` RPC wrappers, and crate-split facade glue) |
| **7. Duplicated logic** (cross-driver home/hook/transcript clones, 4× retention sweeps, Python `worker-processes` clone of `workspace_procs`, duplicate HTTP retry / JWT / `test_git`)                                 |    **+28,000** |        **2.1%** | `sampled` (summed across audited cross-driver and cross-tool duplication clusters in Sections 3 & 4)                                                                                                                                                        |
| **8. Incremental migrations, backfills & compatibility paths**                                                                                                                                                         |    **+17,500** |        **1.3%** | `measured` + `sampled` (`13,832` `measured` prod lines in `work-db` migrations/backfills — up from ~3.5k — plus ~7,200 lines in legacy handoff, `CodexProvider::Bedrock` rollback, `bossctl-offline` split, and dual-socket shims)                          |
| **9. Net new production feature logic** (5 new agent drivers, hub-spoke fleet, coordinator chat/ACP, `merge-poller`/Trunk/conflict ladder, structured proposals/gatekeeper/progression, cost/quota reporting)          |   **+322,450** |       **24.7%** | `sampled` (residual of `+459,950` `measured` production non-comment code after subtracting categories 6–8)                                                                                                                                                  |
| **Total `tools/boss` Rust Growth**                                                                                                                                                                                     | **+1,307,994** |      **100.0%** | `measured`                                                                                                                                                                                                                                                  |

**Key takeaway:** **57.5%** of the 1.31M new lines in `tools/boss` are tests (`+751,381` lines, `measured`), and another **7.4%** are production comments and blank lines (`+96,663`, `measured`). Within the **+459,950** lines of non-comment production Rust, roughly **70%** is genuine new subsystem capability (hub-spoke fleet, 5 additional agent harnesses, ACP coordinator chat, autonomous merge/review/conflict pipelines, cost/quota telemetry) and **~30% (~137,500 lines)** is boilerplate, cross-driver/cross-layer duplication, and historical migration/compatibility accumulation.

_(In Swift, the +230,318-line jump from 93.3k to 323.6k splits into ~118k new tests, ~26.1k in-app screenshot capture harnesses/fixtures compiled directly into `Boss.app` and `BossIOS.app`, ~12.8k for the new `app-ios` client, ~15.4k in `lib/swift/diff-viewer`, and ~58k of new `app-macos` views and untyped JSON IPC adapters — `measured`.)_

---

## 2. Dead code and unreachable surfaces

### 2.1 How unreachability was established

Rust's built-in `dead_code` lint only checks private and `pub(crate)` items inside each crate; **any `pub` function, struct, enum, or constant exported by a `rust_library` target is silently exempt**, even if zero downstream targets import it. Similarly, wire enum variants matched in a server router look "used" to the compiler even when zero client binaries ever construct or serialize them.

Unreachability was established with four stacked checks (`measured`):

1. **Binary root & Bazel/Cargo reverse-dependency graph:** Enumerated all 33 non-`testonly` `rust_binary` targets across all `BUILD.bazel` files plus `macos_application` (`Boss.app`) and `ios_application` (`BossIOS.app`), and computed incoming production vs. test edges for all 223 workspace crates.
2. **Whole-monorepo production AST/token index:** Partitioned all 4,193 `.rs` files into production lines vs. test lines (resolving `tests/`, `*_tests/`, `test_support*`, and brace-balanced `#[cfg(test)]` blocks), stripped comments and `use` / `pub use` re-exports, and identified every `pub` definition whose identifier never occurs in any production expression outside its own definition.
3. **Cross-language wire tag & `.proto` RPC audit:** Scanned all `.rs` and `.swift` production files (`cli`, `bossctl*`, `client`, `app-macos`, `app-ios`, `spoke*`) for both Rust variant names and serialized `snake_case` / `lowerCamelCase` JSON tags and Tonic/gRPC method names.
4. **Git history (`jj log`) freshness check:** Checked recent commit timestamps on every zero-caller crate/module to separate **genuinely dead or abandoned code** from **in-flight multi-PR backends landed in late December 2026** (Section 2.4).

### 2.2 Confirmed dead crates, subsystems, commands, and wire items (`measured`)

| Surface                                                                                 | Location                                                                                                                                           |                                         Prod / Test / Total Lines | Evidence of Unreachability                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| --------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------: | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **1. Orphaned `blocked-pr-diagnosis` crate**                                            | `tools/boss/engine/blocked-pr-diagnosis`                                                                                                           |                                950 / 699 / **1,649** (`measured`) | **0 incoming dependencies** in any `BUILD.bazel`, `.bzl`, or `Cargo.toml` file repo-wide. Doc comment cites integration with `mono#3242` (~2,400 PRs ago), which never wired it — yet workers spent 6 later PRs (`mono#3735`, `#3759`, `#3977`, `#4237`, `#4328`, `#4326`) resolving merge conflicts and fixing review findings inside this dead crate.                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| **2. Unshipped Boothby groundskeeper storage & pre-image capture**                      | `work-db/src/boothby.rs`, `work-db/src/tests/t28.rs`, `protocol/src/boothby.rs`, hooks in `updates.rs`/`workitems.rs`/`attentions.rs`/`parking.rs` |                              1,015 / 832 / **1,847** (`measured`) | Only Task 1 (schema + pre/post-image hooks) landed >2 months ago. **0 production callers** invoke `WorkDb::arm_boothby_action` or insert into `boothby_passes`; `boothby_findings` and `boothby_cursors` tables have **0 reads and 0 writes** anywhere; every human/engine task mutation still runs a dead actor check.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| **3. Broken `checkleft_package` crate & unbuilt `checkleft/examples/*`**                | `tools/checkleft_package`, `tools/checkleft/examples/*.rs`                                                                                         |                                911 / 232 / **1,143** (`measured`) | `checkleft_package` has `visibility:private` and **0 Bazel, Cargo, or CI callers**; calls `copy_tree(package_root.join("api"))` on a deleted `tools/checkleft/api/` directory (retired when `checkleft-release.sh` moved to `bin/release`). `examples/*.rs` (286 lines) have no `BUILD.bazel` target and are never compiled by Bazel/CI.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| **4. Unimplemented stacked-change & deprecated PR commands in `cube`**                  | `tools/cube/src/app/{change.rs, dispatch.rs, pr.rs}`, `src/store.rs`, `pr_push_tests.rs`                                                           |                           ~1,000 / ~900 / **~1,900** (`measured`) | 6 CLI verbs (`cube graph`, `cube doctor`, `cube stack rebase`, `cube change checkout`, `cube pr sync`, `cube pr merge`) unconditionally return `CubeError::NotImplemented` with 0 callers. `cube change info` and `--parent` have 0 callers (and `cube change create` leaks a never-read, never-GC'd row into SQLite `changes` on every Boss dispatch). `cube pr ensure` (`ensure_pr_deprecated`) and `cube pr push` (`pr_push`, 325 prod lines) have **0 production callers** (superseded by `cube pr create` / `pr update`).                                                                                                                                                                                                                                                                                                        |
| **5. Dead `FrontendRequest` (9) and `FrontendEvent` (16) JSON wire variants**           | `tools/boss/protocol/src/wire/*`, `request_contract.rs`, `engine/app/src/app/*`                                                                    |                              ~650 / ~750 / **~1,400** (`sampled`) | Verified **0 senders** across all Rust and Swift clients (`cli`, `bossctl`, `app-macos`, `app-ios`): `GetAutomationOpenTaskCount` (superseded by inline count on `AutomationsList`), `CreateAttentionItem` / `GetAttentionItem` / `ListAttentionItems` (superseded by `AttentionGroup` RPCs), `CreateExecution` / `CreateRun`, `ListLiveStatusDisabledSlots` / `SetLiveStatusEnabled`, `RecordEffortEscalation` (superseded by `boss propose effort-escalation`), plus `AutomationRunResult` (0 emitters and 0 consumers) and 7 push events ignored by every client (`CiFixAttemptGranted`, `CiNeverStartsAlert`, `CiRemediationFlakyRetriggered`, `CoordinatorRecreated`, `PrReconcilersKicked`, `ProbeDeliveryEscalated`, `ProbeReplied`). _(Excludes the 3 `NonBlockingReviewFindings` requests added 2026-12-23 in `mono#4926`.)_ |
| **6. Unused `protocol-client` & `protocol-spoke` gRPC RPCs and retired enums**          | `protocol-client/proto/.../coordinator.proto`, `protocol-spoke/proto/.../spoke.proto`, `client-grpc`, `coordinator-chat`, `host-execution`         |                                ~420 / ~380 / **~800** (`sampled`) | `CoordinatorService.{CancelTurn, EnsureInstance, RecreateInstance}` have **0 external client callers** (`coordinator.proto:14` states _"Clients should call StopTurn"_). In `spoke.proto`, `Command::Read(ReadArtifact)` (0 hub senders, 0 spoke handlers), `ArtifactKind::SpokeLog` (0 refs), `WorkerMethod::ProposalStatus` (0 callers/handlers), and `WorkspaceKind::{RestoreRebased, PrepareRecoveryPr, ReconcileBookmark, CheckpointBaseline}` (explicitly rejected as `retired_operation` in `host-execution/src/validation.rs:26-30`) are dead.                                                                                                                                                                                                                                                                                |
| **7. Discontinued driver topologies & legacy Bedrock rollback harness**                 | `engine/driver/src/{registry.rs, lib.rs, codex.rs, opencode/transcript.rs}`, `worker-settings`, `live-status-runtime`                              |                                ~420 / ~530 / **~950** (`sampled`) | `ProgressIngressKind::StdoutJsonl` and `WorkerProcessLifetime::OneTurnPerProcess` are explicitly banned by registration-time `assert!` guards in `driver/src/registry.rs:196-237` (their engine reaper/pipe wiring was already deleted), yet enum arms and synthetic test suites persist. `CodexDriver(CodexProvider::Bedrock)` (~550 lines) is retained solely as a pre-OpenCode rollback harness scheduled for retirement after 20 Bedrock trial families.                                                                                                                                                                                                                                                                                                                                                                          |
| **8. Duplicate `test_support` compiled into production `work-db` + dead SQLite tables** | `work-db/src/test_support*`, `work-db/src/lib.rs:1255`, `work-db-test-support`, `schema_baseline.rs`                                               | ~550 deleted (+1,689 moved out of prod compile unit) (`measured`) | `work-db` unconditionally compiles `pub mod test_support;` + `*_for_test` helpers (**1,689 prod lines**) into production `boss_work_db`, duplicating `work-db-test-support` (653 lines; `work-db-test-support/src/lib.rs:8-10` notes the redundant copy). Also: SQLite table `magic_wand_dispatches` has **0 reads and 0 writes** (retired in `mono#1738`), and `work_capability_requirements` is queried on every dispatch (`host_storage.rs:510`) despite having **0 production `INSERT`/`UPDATE` statements** anywhere in the repo.                                                                                                                                                                                                                                                                                                |
| **9. Dead views, fetchers, and model inputs in `app-macos` (Swift)**                    | `app-macos/Sources/{WorkCardBadges.swift, GitHubContentFetcher.swift, Models+Products.swift, Comments/CommentHighlightOverlay.swift}`              |                         ~1,300 / ~1,000 / **~2,300** (`measured`) | In `WorkCardBadges.swift`, **11 of the pre-unified-status-row SwiftUI badge `View` structs (~840 of 1,305 prod lines)** are never rendered in production (5 have 0 refs anywhere: `CIAutoFixedBadge`, `MergeQueueBadge`, `PrReviewIndicator`, `ResolvingConflictsBadge`, `ResolvingCIFailureBadge`; 6 exist only for their own unit tests: `CIFailureChip`, `PrCiIndicator`, `PrConflictIndicator`, `PrInRevisionIndicator`, `MergeBlockingBadge`, `AIReviewStateBadge`). `GitHubContentFetcher.swift` (227 prod lines + tests) has **0 production callers** since design-doc fetching moved to Rust. Three input structs in `Models+Products.swift` (~150 prod lines) have 0 production callers.                                                                                                                                     |

### 2.3 Dead `pub` items hidden from `rustc` (`measured` + `sampled`)

Scanning all 13,894 `pub` definitions in production Rust files (ignoring `use` / `pub use` re-exports) found **676 `pub` functions and types (`6,073` direct wrapper/item lines, `measured`) with zero production references outside their own definition**:

- **75 `pub` items (`560` direct lines, `measured`) have zero callers in both production AND tests** — 26 in `work-db` (e.g., `update_automation_run_detail_for_triage_execution`, `last_live_design_postmortem_for_project`, `submit_worker_proposal_with_guide_and_liveness`, `apply_observed_review_verdict_proposal_reporting_with_policy`, `reconcile_gatekeeper_events_on_startup`, `find_product_id_by_repo_remote_url`, `set_engine_audit_sink`), 5 in `core` (`settle_after_clean_probe_with_review_fix`, `serve_with_merge_probe`, `refresh_local_driver_slug`, `redactor_for_work_db`, `remote_worker_pid_path`), 5 in `checkleft` (`fix_component_check` — an unwired 35-line WASM autofix host method, `current_changeset`, `contains_added_line`, `resolve_all`, `binary_version_string`), 4 in `protocol` (`EffortAuditAnnotation`, `BoothbyCursor`, `resume_with_addendum`, `event_traversal`), 3 in `cube` (`list_workspace_setup_states`, `workspace_logs_path_in`, `failed_count`), and 2 in `storage-values` (`QuotaRunCounterSnapshot::counters_equal`, `SharedFact::to_view`).
- **601 `pub` items (`5,513` direct lines, `measured`) have zero production callers and exist solely because tests call them** — led by **211 `pub` methods in `work-db` (`3,299` direct lines)** such as `surface_design_doc_conflict_on_approve` (83L), `stale_lease_to_reclaim_for_workspace` (70L), `list_route_decisions` (61L — `route_decisions` rows are written in production, never read!), `record_worker_no_op_completion` (54L), `merge_intent_review_clearance` (51L), and `prune_spoke_ingress` (41L — retention pruner implemented in `work-db` with no engine sweep calling it!), plus `cube::Store::claim_workspace` (140L in `tools/cube/src/store.rs:410`), `pr_review_sources::rendered_target_or_pinned_fallback` (59L), `protocol::DoneSections::for_local_day` (58L), `recovery::apply_recovery_patch` (52L), `utility_usage::record_propose_agent_usage` (42L), and 4 of 6 functions in `lib/rust/git_utils/src/jj_provenance.rs` (99 prod / 77 test lines).
- **564 additional `pub` items in `work-db` (`8,685` lines, `measured`)** are called only _within_ `work-db` itself. Narrowing over-exposed `pub` items to `pub(crate)` or `#[cfg(test)]` across `work-db`, `core`, `app`, `driver`, `cube`, and `checkleft` lets `rustc` expose transitive private helpers too, yielding **~2,800–3,500 lines (`sampled`)** of safe dead-code deletion (after verifying whether forgotten hooks like `prune_spoke_ingress` should be wired instead of deleted).

### 2.4 Historical database migrations (`work-db` baseline squash: `15,000–19,000` lines, `sampled`)

`work-db` currently registers **316 migrations (`measured`)** in `tools/boss/engine/work-db/src/schema_migration_registry.rs`:

- `32` already-squashed baseline placeholders (`v001..v032`, 7 lines of code at `schema_migration_registry.rs:8-14`).
- `28` frozen integer-era migrations (`00000000_0000_v033_*` .. `v060_*`).
- `256` UTC-named migrations (`6` from Oct 2026, `161` from Nov 2026, `88` from Dec 2026, plus `boss_activity_ledger::MIGRATION_ID`).

Across `work-db`, migration and upgrade infrastructure totals **`26,731` lines (`measured`)**: **`13,832` production lines** (`5,537` in 21 dedicated `schema_*.rs` files + `7,249` across 233 `migrate_*` functions and DDL constants scattered in domain modules + `1,046` in 6 backfill files) and **`12,899` migration/upgrade test lines**.

Per `tools/boss/docs/database-migrations.md` and `src/schema_migrations.rs:62-67`, historical IDs cannot simply be deleted from `registry::all()` because startup rejects any database containing applied IDs unknown to the binary. However, Boss **already** has a proven baseline-squash pattern (used at Boss `1.0.707`, schema 32):

1. Advance `SCHEMA_COMPATIBILITY_FLOOR` to a released December 2026 cutoff `T_floor` and update `schema_baseline.rs` + the `RELEASED_SCHEMA` JSON golden.
2. Retain the ~230–280 squashed IDs in a compact `const SQUASHED_MIGRATION_IDS: &[&str]` array mapped to `apply: |_| Ok(())` (1 line per ID) and require `schema_migrations` on existing databases to contain that baseline set.
3. Delete the entire integer-era bootstrap (`schema_legacy_sql.rs` 337L, `execution_recovery_rearm.rs` 156L, legacy integer seeding in `schema_init.rs`), ~200+ one-off `migrate_*` functions/backfills (`traffic_split_migration.rs` 328L, `launch_flag_fold_migration.rs` 260L, historical table-copy rebuilds), and ~8,000–10,000 lines of pre-floor column-drop upgrade tests — **net 15,000–19,000 lines removed (`sampled`)** and faster in-memory test DB initialization.

### 2.5 Recently landed, currently unwired backends (`14,838` lines, `measured` — NOT classified as dead)

Git history distinguishes three large zero-caller subsystems that landed in mid-to-late December 2026 as staging PRs for multi-PR features:

- `tools/boss/engine/router` (5,834 lines) + `tools/boss/engine/router-fleet` (1,605 lines) = **7,439 lines (`measured`)**, landed Dec 22–23 (`mono#4908`, `#5382`, `#5385`) awaiting shadow-routing integration.
- `NonBlockingReviewFindings` RPC + `work-db` routing (`app/non_blocking_review_routing*`, `protocol/types/non_blocking_review.rs`, `work-db/src/review/non_blocking_finding_routing*`) = **3,940 lines (`measured`)**, landed Dec 23 (`mono#4926`, `#5471`) awaiting UI/CLI callers.
- `tools/boss/engine/auto-merge-policy` (807 lines) + `work-db/src/auto_merge*` (2,652 lines) = **3,459 lines (`measured`)**, landed Dec 9–14 (`mono#4473`, `#4474`) with 0 production callers outside `work-db` tests.

These are excluded from dead-code deletion totals, though `auto-merge-policy` / `auto_merge` (now 2–3 weeks unwired) is flagged in Section 5 to confirm it has not stalled.

---

## 3. Structural repetition

The largest shrinkage opportunities in active production code come from four repo-wide structural patterns rather than small local helper clones.

```mermaid
flowchart LR
    subgraph Current["Current JSON RPC Plumbing (7 Rust files + untyped Swift)"]
        A1["protocol/types/*.rs"] --> A2["wire/requests.rs (304 variants)"]
        A2 --> A3["request_contract.rs (304 arms)"]
        A3 --> A4["app/dispatch.rs (304 arms)"]
        A4 --> A5["app handler (281 re-unpacks)"]
        A5 --> A6["wire/events.rs (274 variants)"]
        A6 --> A7["cli & bossctl (240 wrappers)"]
    end
    subgraph Target["Collapsed Declarative RPC Table"]
        B1["define_rpcs! (request -> reply + contract)"] --> B2["Generated router & typed client.call(Req)"]
        B2 --> B3["Typed handler fn(&Dispatch, Req) -> RpcResult<Resp>"]
    end
```

### 3.1 Pattern A: Multi-layer JSON RPC & event plumbing (`~9,500–11,500` lines removable, `sampled`)

Every JSON frontend verb between `cli`/`bossctl`/`app-macos` and `engine/app` touches **7–8 separate files**:

1. Input/output types in `tools/boss/protocol/src/types/*.rs`.
2. A `FrontendRequest` enum variant in `protocol/src/wire/requests.rs` or `requests_tail.rs` (**304 variants across 3,483 prod lines**, `measured`).
3. A dedicated single-reply `FrontendEvent` variant in `protocol/src/wire/events.rs` (**274 variants across 2,206 prod lines + 3,460 wire fixture/test lines**, `measured`, of which ~170 are point-to-point replies never broadcast over pub/sub).
4. An exhaustive match arm in `protocol/src/request_contract.rs` (**905 prod + 1,383 test lines**, `measured`) plus `engine/app/src/app/background_confinement.rs` (**356 lines**, `measured`).
5. A router arm in `engine/app/src/app/dispatch.rs` (**612 prod lines**, `measured`).
6. A `handle_*` function (**326 handlers**, `measured`) that destructures `Dispatch` and re-matches `let FrontendRequest::Foo { .. } = req else { unreachable!() };` (**281 redundant `unreachable!()` unpackings**, `measured`: 241 in `engine/app`, 24 in `rpc-work-catalog`, 14 in `rpc-reporting`, 2 in `cli`).
7. A client wrapper in `cli` or `bossctl` (**240 sites**, `measured`: 73 `rpc_call!` wrappers + 167 open-coded `.send_request(...)` matches).

#### Worked example (`tools/boss/engine/rpc-work-catalog/src/ideas.rs:44-81` & `tools/boss/cli/src/idea_commands.rs:100-121`)

**Current form (60 lines across handler + CLI wrapper, plus 4 enum/router/contract arms elsewhere):**

```rust
// Server: tools/boss/engine/rpc-work-catalog/src/ideas.rs:44-81
pub async fn handle_list_ideas(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch { work_db, sink, request_id, .. } = ctx;
    let FrontendRequest::ListIdeas { product_id, status } = req else {
        unreachable!()
    };
    match work_db.list_ideas(&product_id, status) {
        Ok(ideas) => send_response(&sink, &request_id, FrontendEvent::IdeasList { product_id, ideas }),
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

pub async fn handle_get_idea(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch { work_db, sink, request_id, .. } = ctx;
    let FrontendRequest::GetIdea { id } = req else {
        unreachable!()
    };
    match work_db.get_idea(&id) {
        Ok(Some(idea)) => send_response(&sink, &request_id, FrontendEvent::IdeaResult { idea }),
        Ok(None) => send_response(&sink, &request_id, FrontendEvent::WorkError {
            message: format!("unknown idea: {id}"),
        }),
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

// Client: tools/boss/cli/src/idea_commands.rs:100-121
pub(crate) async fn list_ideas(
    client: &mut BossClient,
    product_id: &str,
    status: Option<boss_protocol::IdeaStatus>,
) -> Result<Vec<Idea>, CliError> {
    rpc_call!(
        client,
        FrontendRequest::ListIdeas { product_id: product_id.to_owned(), status },
        "idea list",
        FrontendEvent::IdeasList { ideas, .. } => ideas,
    )
}
```

**Smaller form (preserving byte-identical `"type": "list_ideas"` → `"type": "ideas_list"` wire JSON so `app-macos` needs zero changes):**

```rust
// 1. Co-located declaration in `boss-protocol` generates request/reply structs,
//    `RpcRequest` trait impl, `FrontendRequest` serde tags, and `request_contract` metadata:
define_rpcs! {
    #[rpc(tag = "list_ideas", reply_tag = "ideas_list", contract = bulk_read(Coordinator, Deny), bg_read)]
    pub struct ListIdeas { pub product_id: String, pub status: Option<IdeaStatus> }
        -> pub struct IdeasList { pub product_id: String, pub ideas: Vec<Idea> };

    #[rpc(tag = "get_idea", reply_tag = "idea_result", contract = bulk_read(Coordinator, Deny), bg_read)]
    pub struct GetIdea { pub id: String }
        -> pub struct IdeaResult { pub idea: Idea };
}

// 2. Server (`ideas.rs` — 11 lines instead of 38; router unpacks once and maps `RpcResult` -> wire):
pub async fn list_ideas(ctx: &Dispatch, req: ListIdeas) -> RpcResult<IdeasList> {
    Ok(IdeasList { ideas: ctx.work_db.list_ideas(&req.product_id, req.status)?, product_id: req.product_id })
}

pub async fn get_idea(ctx: &Dispatch, req: GetIdea) -> RpcResult<IdeaResult> {
    let idea = ctx.work_db.get_idea(&req.id)?.ok_or_else(|| RpcError::work(format!("unknown idea: {}", req.id)))?;
    Ok(IdeaResult { idea })
}

// 3. Client (`cli` / `bossctl` — 0 per-verb wrapper functions needed):
let ideas = client.call(ListIdeas { product_id, status }).await?.ideas;
```

**Count & savings (`sampled`):** Applies to **281 server handlers** (~4,500–5,500 prod lines), **240 client call sites** (~2,500–3,500 prod lines), **304 `request_contract` / `background_confinement` arms** (~700 lines), and **~170 single-reply `FrontendEvent` variants + wire fixtures** (~2,000+ prod and test lines) = **~9,500–11,500 lines removed**.

---

### 3.2 Pattern B: Hand-written SQL column lists, positional row mappers, and connection wrappers in `work-db` (`~7,350–8,950` prod lines removable, `sampled`)

Across `work-db`'s 216,904 production lines (`measured`):

- **109 `map_*` functions (`118` `&Row` decoders across `3,486` prod lines, `4,714` `row.get(i)` calls)** hand-number positional indices `0..61`, repeating `.filter(|s| !s.is_empty())` **447 times** and `row.get::<_, i64>(i)? != 0` **57 times** (`measured`). Positional drift already exists (e.g., `map_ci_remediation` in `work-db/src/mappers.rs:994-996` maps indices `22, 24, 23, 25`).
- **Wide column lists are pasted inline instead of shared:** `work_executions`'s 40-column projection is hand-pasted **21 times** across 6 files even though `EXECUTION_COLUMNS` already exists (`executions_runs.rs:92`); `tasks`'s 36–68 column list is pasted **12 times** across 4 files alongside **11 separate `map_task*` variants** (`441` lines in `mappers.rs:226-666`) differing only in trailing columns (`measured`).
- **Query and connection ceremony repeats thousands of times:** **592** multi-row `prepare` + `query_map` + `collect` blocks, **726** `.query_row(...).optional()?` blocks, **347** zero-SQL `&self` connection/transaction forwarding methods (`3,138` executable lines), **133** `_as_actor` / `_with_provenance` / `_with_basis` 3-to-5-deep overload forwarders, and **27** files hand-rolling dynamic `ToSql` filter/patch builders instead of using `work-db/src/list_filter.rs` (`measured`).

#### Worked example (`tools/boss/engine/work-db/src/planner_runs.rs:56-74, 112-115, 266-361`)

**Current form (`99` executable lines, `measured`):**

```rust
fn map_planner_run(row: &Row<'_>) -> rusqlite::Result<PlannerRun> {
    Ok(PlannerRun {
        id: row.get(0)?, project_id: row.get(1)?, product_id: row.get(2)?,
        design_task_id: row.get(3)?, caller: row.get(4)?, doc_ref: row.get(5)?,
        model: row.get(6)?, input_summary: row.get(7)?, raw_output: row.get(8)?,
        effort_audit: row.get(9)?, notes: row.get(10)?, outcome: row.get(11)?,
        result_summary: row.get(12)?, created_at: row.get(13)?, updated_at: row.get(14)?,
    })
}

const SELECT_PLANNER_RUN: &str = "SELECT id, project_id, product_id, design_task_id, caller,
            doc_ref, model, input_summary, raw_output, effort_audit,
            notes, outcome, result_summary, created_at, updated_at
     FROM planner_runs";

pub fn update_planner_run(&self, id: &str, patch: PlannerRunPatch) -> Result<Option<PlannerRun>> {
    let now = now_string();
    let mut sets: Vec<String> = vec!["updated_at = ?1".to_owned()];
    let mut extra_params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(now.clone())];
    macro_rules! push_field {
        ($field:expr, $col:literal) => {
            if let Some(val) = $field {
                extra_params.push(Box::new(val));
                sets.push(format!("{} = ?{}", $col, extra_params.len()));
            }
        };
    }
    push_field!(patch.outcome, "outcome");
    push_field!(patch.doc_ref, "doc_ref");
    push_field!(patch.model, "model");
    push_field!(patch.input_summary, "input_summary");
    push_field!(patch.raw_output, "raw_output");
    push_field!(patch.effort_audit, "effort_audit");
    push_field!(patch.notes, "notes");
    push_field!(patch.result_summary, "result_summary");
    let id_idx = extra_params.len() + 1;
    extra_params.push(Box::new(id.to_owned()));
    let sql = format!("UPDATE planner_runs SET {} WHERE id = ?{}", sets.join(", "), id_idx);
    let params_refs: Vec<&dyn rusqlite::ToSql> = extra_params.iter().map(|p| p.as_ref()).collect();
    let changed = { let conn = self.connect()?; conn.execute(&sql, params_refs.as_slice())? };
    if changed == 0 { return Ok(None); }
    self.get_planner_run(id)
}

pub fn list_planner_runs_for_project(&self, project_id: &str) -> Result<Vec<PlannerRun>> {
    let conn = self.connect()?;
    let sql = format!("{SELECT_PLANNER_RUN} WHERE project_id = ?1 ORDER BY created_at DESC, id DESC");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![project_id], map_planner_run)?;
    rows.map(|r| r.map_err(Into::into)).collect()
}
```

**Smaller form (`37` executable lines — 62.6% smaller, while `sql_table_mapper!` still expands to an explicit `PlannerRun { ... }` struct literal so adding any column remains a compile error):**

```rust
sql_table_mapper! {
    const SELECT_PLANNER_RUN from "planner_runs";
    fn map_planner_run -> PlannerRun {
        id, project_id, product_id, design_task_id, caller,
        doc_ref, model, input_summary, raw_output, effort_audit,
        notes, outcome, result_summary, created_at, updated_at,
    }
}

pub fn update_planner_run(&self, id: &str, patch: PlannerRunPatch) -> Result<Option<PlannerRun>> {
    let changed = UpdateBuilder::new("planner_runs")
        .set("updated_at", now_string())
        .set_opt("outcome", patch.outcome)
        .set_opt("doc_ref", patch.doc_ref)
        .set_opt("model", patch.model)
        .set_opt("input_summary", patch.input_summary)
        .set_opt("raw_output", patch.raw_output)
        .set_opt("effort_audit", patch.effort_audit)
        .set_opt("notes", patch.notes)
        .set_opt("result_summary", patch.result_summary)
        .execute_where_eq(&*self.connect()?, "id", id)?;
    (changed > 0).then(|| self.get_planner_run(id)).transpose().map(Option::flatten)
}

pub fn list_planner_runs_for_project(&self, project_id: &str) -> Result<Vec<PlannerRun>> {
    self.query_vec(
        &format!("{SELECT_PLANNER_RUN} WHERE project_id = ?1 ORDER BY created_at DESC, id DESC"),
        params![project_id],
        map_planner_run,
    )
}
```

**Count & savings (`sampled`):** Unifying `TASK_COLUMNS`/`EXECUTION_COLUMNS` (~500–550L) + `sql_table_mapper!` across ~95 mappers and 58 column constants (~1,800–2,200L) + `WorkDb::{query_opt, query_vec, with_immediate_tx}` across 592 `query_map`, 726 `.optional()?`, and 347 forwarding wrappers (~3,800–4,600L) + `UpdateBuilder`/`ListFilterQuery`/`json_each` across 55 dynamic query sites (~550–700L) + collapsing 133 `_as_actor`/`_with_provenance` overloads onto a `WriteAttribution` struct (~700–900L) = **~7,350–8,950 production lines removed**.

---

### 3.3 Pattern C: Per-driver retention crates, hourly DB sweeps, and `bossctl` verbs (`~2,100` lines + 3 crates removable, `measured` + `sampled`)

`driver-home-retention` (`614` lines) extracted the age-and-byte retention algorithm, **but left behind three thin per-driver wrapper crates** (`grok-home-retention` 116L, `agy-home-retention` 229L, `codex-rollout-retention` 207L), **four near-identical sweep modules in `engine/core`** (`codex_home_retention_sweep.rs` 480L, `grok_home_retention_sweep.rs` 613L, `agy_home_retention_sweep.rs` 614L, `opencode_home_retention_sweep.rs` 140L), and **three duplicated `bossctl` handlers** (`bossctl/src/homes.rs` 238L) totaling **`3,251` lines (`measured`)**. Worse, `server.rs:2118-2146` runs **four separate hourly loops**, each scanning the full `work_executions` table (`4 × 7,836 = 31,344` SQLite pages/hour), while `kiro` has **no retention sweep at all**, leaking `$TMPDIR/boss-kiro-homes` past 14 days.

#### Worked example (`grok-home-retention` + 4 `engine/core/*_home_retention_sweep.rs` modules)

```rust
// BEFORE: repeated across 3 wrapper crates + 4 sweep modules + 3 bossctl enums (3,251 lines):
pub const DEFAULT_MAX_AGE_DAYS: u64 = 14;
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 500 * 1024 * 1024;
pub struct GrokHomeRetentionPolicy { pub max_age: Duration, pub max_total_bytes: u64 }
// ... 4 separate hourly spawn_loop()s, each scanning work_db.list_executions_with_driver_runtime_state()

// AFTER: 1 table in `driver-home-retention` + 1 single-pass sweep covering all 5 harnesses (~1,150 lines):
pub struct HarnessRetentionSpec {
    pub harness: &'static str,
    pub age_days_env: &'static str,
    pub max_bytes_env: &'static str,
    pub extract_home: fn(&DriverRuntimeState) -> Option<PathBuf>,
    pub assert_safe_to_delete: fn(&Path) -> anyhow::Result<()>,
    pub protect_for_transcripts: Option<fn(&Path) -> bool>,
    pub pre_delete: Option<fn(&DriverRuntimeState) -> anyhow::Result<()>>,
}
```

**Count & savings (`sampled`):** Deletes **3 workspace crates**, collapses **9 Rust modules (`3,251` → `~1,150` lines = `~2,100` lines removed: ~880 prod + ~1,220 duplicated test)**, cuts hourly SQLite `work_executions` read volume by **75%**, and plugs Kiro's leaked-homes bug.

_(A parallel micro-crate merge folds `jsonl-append` [152p], `day-rotated-log` [199p], and `log-rotation` [293p] into `tools/boss/log-files`, removing **3 more micro-crates** and ~300 lines of manifest/re-export glue while keeping the `<base>.<unix_seconds>` on-disk contract intact.)_

---

### 3.4 Pattern D: Cross-tool infrastructure & near-identical conversion layers (`~3,000–4,200` lines removable, `sampled`)

1. **Duplicate process-table scanner (`tools/boss/worker-processes` [808 lines: 113 Rust + 382 Python + 313 test] vs. `lib/rust/workspace_procs` [2,236 lines], `measured`):** `worker-processes/src/processes.py` re-implements `workspace_procs`'s entire Darwin `libproc` (`proc_listpids`, 136-byte `proc_bsdinfo`, 2352-byte `vnodepathinfo`, `KERN_PROCARGS2`) and Linux `/proc` scanner via Python `ctypes`, and its Bazel-server exemption predicate has already drifted from `workspace_procs::bazel::is_bazel_server`. Extending `workspace_procs` with optional birth-pinned PID-file registration lets all local and spoke hosts delete the Python FFI clone (**~450 lines removed**, `sampled`, once SSH-only agentless hosts use `boss-spoke` or retire).
2. **Duplicate HTTP retry, `rustls` initialization, GitHub App JWT, and `test_git` across `boss`, `checkleft`, `repobin`, and `cube` (`measured`):**
   - `tools/checkleft/src/http_retry.rs` (**889 lines**: 424p / 465t) duplicates `tools/boss/http_retry` (131L) + `tools/boss/backoff` (78L), while `rustls` ring provider `OnceLock` initialization is duplicated 4 times (`boss/http_retry`, `boss/github`, `checkleft/src/vcs.rs`, `release/src/http_runtime.rs`) (**~650 lines removable**, `sampled`).
   - `tools/checkleft/src/github_app_auth.rs` (**463 lines**: 237p / 226t) and `tools/boss/github/src/lib.rs` (~180p) implement identical 9-minute RS256 GitHub App JWT signing and installation-token exchange (**~300 lines removable**, `sampled`).
   - `test_git` (`init_repo_with_branch` + `symbolic-ref HEAD`) is copy-pasted across `boss/engine/test-git` (454L), `checkleft/src/test_git.rs` (95L), and `repobin/src/test_git.rs` (70L); hosting `test_git.rs` inside `checkleft` forces `tools/checkleft/BUILD.bazel` to compile all 30,902 prod lines of `checkleft_lib` **twice** (`:checkleft_lib` and `:checkleft_lib_test_support`). Extracting `//lib/rust/test_git` removes **~165 lines** (`measured`) and eliminates an entire duplicate 30.9k-line `rustc` action.
   - `tools/checkleft/src/vcs.rs` (~280 lines) duplicates `lib/rust/git_utils/src/repo_slug.rs`, and `lib/rust/process_runner/src/lib.rs:25-54` even defines two identical `ETXTBSY` retry functions (`retry_on_etxtbsy` and `retry_text_file_busy`) back-to-back (**~295 lines removable**, `measured`).
3. **Near-identical proto ↔ domain conversions (`274` conversion functions/impls across 19 Boss crates, `measured`):** In particular, `protocol/src/types/coordinator_chat.rs` (**954 lines**) defines 14 `CoordinatorChat*` JSON structs that mirror `protocol-client`'s `coordinator.proto` (**292 lines**) field-for-field, bridged by hand in `engine/client-grpc/src/coordinator_mapping.rs` (**446 lines**). Generating or sharing one canonical domain representation with thin wire adapters removes **~1,200–1,800 lines (`sampled`)**.

---

## 4. Third-party crates

Both root `Cargo.toml` (`[workspace.dependencies]`) and `Cargo.lock` (`@mono_crates_rs`) were audited. Several high-fit crates are **already compiled in `Cargo.lock`** as transitive dependencies of `tonic`, `reqwest`, `rusqlite`, or `serde_with`, giving **zero new crate downloads and zero extra compile cost**.

### 4.1 Viable replacements (`~1,100–1,600` lines removable, `sampled`)

| Hand-Rolled Code                                                                                                                                              | Current LOC (`measured`) | Replacement Crate                                                                                                | License & Maintenance                                                | Dep & Compile Cost                                                                  |                        Est. Lines Removed (`sampled`) | Behavior Changes & Notes                                                                                                                                                                                                                                                                                                                                        |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------- | -----------------------: | ---------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------- | ----------------------------------------------------------------------------------- | ----------------------------------------------------: | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `engine/attachments/src/http.rs` (raw `TcpListener` HTTP/1.1 request parser & framing)                                                                        |        544p / 240t (784) | **`axum` 0.7.9** or **`hyper` 1.10.1** _(already in `Cargo.lock` & linked into `boss-engine` via `tonic`)_       | MIT; official `tokio-rs`, actively maintained                        | **Zero** (already compiled in `boss-engine`)                                        |                               **~230** (~140p / ~90t) | `http.rs`'s comment claiming `hyper`/`axum` would add a new dependency tree is obsolete since `client-grpc` landed. Keep the loopback `Host` DNS-rebinding middleware and CSP headers; `axum` handles `HEAD` body stripping and `Content-Length` natively.                                                                                                      |
| `engine/utils/src/format_local.rs` (`unsafe libc::{localtime_r, mktime, strftime}` + Gregorian `civil_day`)                                                   |         205p / 97t (302) | **`jiff` 1.0.3** _(already in `Cargo.lock`)_ or **`chrono` 0.4 (`clock`)** _(already in `Cargo.toml`)_           | `jiff`: MIT/Unlicense (BurntSushi, active); `chrono`: MIT/Apache-2.0 | **Zero** (both already in `Cargo.lock`)                                             | **~130p** (+ deletes all **5 `unsafe` C FFI blocks**) | `format_local.rs` used `libc` only because `Cargo.toml` disabled `chrono`'s `clock` feature. Verify test cases that mutate `TZ` at runtime (`localtime_r` re-reads `TZ` per call; pass explicit tz or `TimeZone::system()` in tests).                                                                                                                           |
| `engine/pr-diff/src/{cache,single_flight}.rs` + `engine/design-docs/src/cache.rs` (hand-rolled `HashMap` + O(N) `min_by_key` LRU + async coalescing)          |        530p / 210t (740) | **`hashlink` 0.10 (`LruCache`)** _(already in `Cargo.lock` via `rusqlite`)_ or **`moka` 0.12 (`future::Cache`)** | MIT / Apache-2.0; both actively maintained                           | `hashlink`: **Zero**.<br>`moka`: +1 medium crate (`triomphe`/`tagptr`, ~2s compile) |             `hashlink`: **~80p**<br>`moka`: **~220p** | Replaces O(N) eviction scans with O(1) LRU; `moka::future::Cache` with `.weigher(...)` + `.get_with(...)` replaces both `pr-diff/cache.rs` and `pr-diff/single_flight.rs` in ~40 lines (preserve `base_sha` mismatch invalidation on read).                                                                                                                     |
| `engine/timer-wheel/src/wheel.rs` (`BinaryHeap<Reverse<(Instant, String)>>` + lazy-deletion `HashMap` + `Notify` loop)                                        |        154p / 145t (299) | **`tokio-util` 0.7.18 (`time::DelayQueue`)** _(already in `Cargo.lock`)_                                         | MIT; official `tokio-rs`, actively maintained                        | **Near-zero** (enable `features = ["time"]` on existing `tokio-util`)               |                                **~155** (~85p / ~70t) | `DelayQueue::{insert, reset, remove}` natively cooperates with `tokio::time::pause()`. Keep `timer-wheel/src/wake.rs` (99p wall-clock 30s macOS sleep-resume recheck).                                                                                                                                                                                          |
| `tools/boss/backoff` + `tools/boss/http_retry` + `checkleft/src/http_retry.rs` + 5 open-coded async retry loops                                               |      560p / 538t (1,098) | **`backon` 1.3** (external, 0 transitive deps) + shared `lib/rust/http_retry`                                    | Apache-2.0; actively maintained (`Xuanwo/backon`)                    | **Negligible** (~1.5k-line zero-dep crate; deletes `boss-backoff` crate)            |        **~500–650** (combined with `checkleft` dedup) | `backon::ExponentialBuilder` replaces open-coded retry loops cleanly. Note: `boss-backoff::jitter_at(..., unit: f64)` injects deterministic unit jitter in tests; keep a deterministic jitter seed helper for tests.                                                                                                                                            |
| Ad-hoc `line.starts_with("```")` fence scanners (`planner-validation`, `review-guide`, `coordinator-chat`, `work-db`) + `transcript-markdown::strip_markdown` |                    ~145p | **`pulldown-cmark` 0.13** _(already in `Cargo.toml`, currently used only in `boss-pr-template`)_                 | MIT; actively maintained                                             | **Zero** (already in `Cargo.toml`)                                                  |                                             **~110p** | Fixes latent bugs on 4-backtick carousel fences and list-indented code blocks (the same bug `boss-pr-template` already fixed with `pulldown-cmark`).                                                                                                                                                                                                            |
| `tools/repobin/src/bazel.rs` (`shell-words` dependency) + ANSI strippers (`ci-log-reader`, `kiro/composer_text`)                                              |                    ~170p | **`shlex` 1.3** _(already in `Cargo.toml`)_ + **`anstyle-parse` 1.0** _(already in `Cargo.lock`)_                | MIT / Apache-2.0; actively maintained                                | **Negative** (drops `shell-words` from `Cargo.toml`)                                |               **~65p** (+ 1 crate dependency dropped) | `repobin` can switch `shell_words::split` → `shlex::split` directly. Do **not** replace `boss-shell-quote` (22p) blindly: `boss_shell_quote("foo")` always single-quotes (`'foo'`), whereas `shlex::try_quote` leaves safe words unquoted. For ANSI stripping, `anstyle-parse` handles Buildkite APC (`ESC _bk;t=... BEL`), unlike `console::strip_ansi_codes`. |

### 4.2 Evaluated and rejected crate swaps (worse compile cost or broken contracts)

- **`sqlx`, `diesel`, `sea-query`, or `serde_rusqlite` for `work-db` — Reject:** `sqlx::query!` breaks hermetic remote Bazel builds (`--config=dev-remote`) or creates `.sqlx/` merge-conflict churn across ~2,500 sync `rusqlite` methods; `diesel`'s `table!` macro across 218 tables would severely regress `work_db` `rustc` compile time; dynamic SQL is `<2.6%` of `work-db` (`measured`), making `sea-query` net-verbose; and `serde_rusqlite` would silently default unmapped columns via `#[serde(default)]` on `boss-protocol` structs, breaking the compile-time mapper safety rule.
- **`tracing-appender` or `file-rotate` for `log-files` / `log-rotation` / `day-rotated-log` — Reject:** `tracing-appender` lacks byte-size caps (needed for 100 MiB × 20 `engine-trace.jsonl` limits), and both crates break the deployed `<base>.<unix_seconds>` segment naming contract queried by `bossctl logs` as well as record-timestamp-routed JSONL flushing. Consolidate the four first-party log crates into `boss-log-files` instead.
- **`reqwest-middleware` for HTTP retries — Reject:** Frequently lags `reqwest` `0.13.x` and fights per-call timeout overrides (5s live-status vs. 180s planner calls sharing one `reqwest::Client`).
- **`similar` / `diffy` / `patch` for `unified-patch` (247p) or `comment_anchor` (285p) — Reject:** `unified-patch` strips `@@` line numbers for position-independent diff equivalence and parses free-text LLM line citations (`~L42`, `lines 80–95`); `comment_anchor` implements W3C `TextQuoteSelector` fuzzy anchoring with Hypothes.is runner-up ambiguity rejection. Neither crate covers those semantics.
- **`singleflight-async` for `lib/rust/process_single_flight` (364p) or `engine/single-flight` (148p) — Reject:** `process_single_flight` coordinates across separate `cube` OS processes via `fs4` `flock`, and `engine/single-flight` uses blocking `Mutex`/`Condvar` + a two-slot freshness fence so cancelled async RPC callers cannot abort the leader's SQLite board load.

---

## 5. Features that appear small in usage relative to their size (questions for the repo owner)

The items below are **questions for the repo owner, not autonomous removal recommendations**. Line counts combine dedicated crates plus dedicated feature modules inside `work-db`, `core`, `app`, `protocol`, `cli`, and `bossctl` (`measured`).

| Feature / Subsystem                                                                                                |                                                                                                                              Measured Footprint (Prod / Test / Total) | Observed Usage / Status Signal                                                                                                                                                                                                                                                                                                                          | Question for the Repo Owner                                                                                                                                                                                                                                                                                                                              |
| ------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------: | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **1. AWS Kiro agent driver (`kiro`)**                                                                              |                                                                     **12,950 / 10,780 / 23,730** _(incl. 1,369 prod Python + `driver-quota`/`work-db` credit tables)_ | Largest single driver inside `engine/driver` (22.8% of `driver` prod Rust; `kiro/integrity.rs` alone is 2,709 prod lines). Ships at **0% default traffic share**, local-Mac-only, incompatible with token/USD reports, and `designs/kiro-driver-acceptance-ledger.md` records **0 qualifying live runs and 12 failed acceptance items**.                | Is Kiro still strategic enough to keep maintaining ~23.7k lines (plus bespoke provider-credit schema tables), or should it be retired/archived in favor of `claude`, `codex`, `agy`, `grok`, and `opencode`?                                                                                                                                             |
| **2. Cost, usage, pricing, quota calibration & experiment readouts**                                               |                                                               **48,196 / 51,525 / 99,721** _(8 dedicated crates = 58.2k + 41.5k in `cli`/`work-db`/`protocol`/`app`)_ | Larger than the entire distributed hub-spoke fleet (87.1k) and larger than `cube` (79.8k). `cli/src/cost_*` alone is 10.8k lines (`cost_experiment_format.rs`, `usage-report` 17.4k, `cost-report` 14.6k).                                                                                                                                              | Which cost/usage/experiment surfaces are actively consulted week-to-week, and can one-off historical experiment comparison formatters or redundant CLI/UI report projections be consolidated or retired?                                                                                                                                                 |
| **3. Dual local IPC protocols (`protocol` JSON + untyped `app-macos` `[String: Any]` vs. `protocol-client` gRPC)** |    **`protocol` JSON:** 42,069 / 17,759 / 59,828 Rust + **14,885** `app-macos` `JSONSerialization` Swift<br>**`client-grpc` + `app-ios`:** 15,551 Rust + 12,767 Swift | `app-ios` (`BossClientKit`, 1,189 prod Swift lines) uses typed Protobuf/gRPC, while `app-macos` maintains 14,885 lines of hand-written `[String: Any]` dictionary builders/parsers (`EngineClient*.swift` + `Models*.swift`) over the JSON socket. Meanwhile `app-ios` + `client-grpc` add 28.3k lines for phone/remote access.                         | First: is `app-ios` actively used enough to justify its 28.3k-line gRPC + Swift stack? Second, if `protocol-client` gRPC stays: would migrating `app-macos` (and eventually `cli`/`bossctl`) onto generated Protobuf/gRPC (retiring untyped `[String: Any]` Swift and shrinking `protocol` JSON) align with the long-term engine-as-a-service direction? |
| **4. `checkleft` checks & GitHub Check-Run uploader unused in `spinyfin/mono`**                                    | **~4,800 / ~4,850 / ~9,646** _(8 native checks 4,240L + 2 WASM checks `file/ifchange` 2,285L & `giant-structs-create` 704L + `annotate/_`&`github_app_auth` 2,417L)\* | Zero `CHECKS.yaml` / `CHECKS.toml` or CI scripts in `mono` enable these 10 checks (`code-patterns` includes an 845-line Java checker; `frontend-no-legacy-api` references `fencingtracker`/`usafencing`) or invoke `--annotations=check-run`. However, `checkleft` publishes prebuilt binaries consumed by other repos (`flunge`, `checkleft-sandbox`). | Which of these 10 checks and the `--annotations=check-run` uploader are actively used by `flunge` or other external repos? Can repo-specific checks (`frontend-no-legacy-api`, Java `code-patterns`) or the native-vs-WASM dual check architecture be pruned?                                                                                            |
| **5. Review guides, editorial rules & 20+ MB of committed evaluation transcripts**                                 |                                                           **13,981 / 18,642 / 32,623** Rust _(+ >20 MB in `tools/boss/docs/evaluations/automatic-pr-review-guides/`)_ | Consumed ~476M tokens/week in the Nov 19 token audit, maintains a dedicated `corpus-tool` binary and 32.6k lines across 16 crates, and stores multi-megabyte raw JSONL transcripts in git.                                                                                                                                                              | Are automatic PR review guides and the in-tree evaluation replay harness (`corpus-tool` + committed JSONL packets) delivering proportional review speedups, or could the evaluation corpus move out of git / the feature be simplified?                                                                                                                  |
| **6. External GitHub Issue Tracker sync**                                                                          |                                                                             **4,101 / 4,969 / 9,070** _(`github_tracker` 5.2k + `core/src/external_tracker/_` 3.4k)\* | Polls/syncs external GitHub Issues into Boss work items; `app-macos`'s `SetProductExternalTrackerInput` and `LinkExternalRefInput` have 0 UI callers (`measured`).                                                                                                                                                                                      | Is bidirectional GitHub Issue tracker sync actively used in production products, or are work items filed almost exclusively inside Boss?                                                                                                                                                                                                                 |
| **7. Unrelated personal Robinhood CLI in `mono` (`tools/hood` + `lib/rust/broker-robinhood`)**                     |                                                                                                                                             **2,159 / 1,296 / 3,455** | Standalone Robinhood brokerage CLI (`REPOBIN.toml` entry only; 0 Boss/CI callers; 21 of 41 `pub` items in `broker-robinhood` are unused even by `hood`).                                                                                                                                                                                                | Should `hood` and `broker-robinhood` stay in `spinyfin/mono` (where repo-wide sweeps, clippy aspects, and refactors touch them), or move to a separate personal repo (or at minimum drop the 21 unused `pub` items)?                                                                                                                                     |
| **8. Pre-integration `auto-merge-policy` + `work-db/src/auto_merge*`**                                             |                                                                                                             **1,764 / 1,695 / 3,459** _(+ JSON calibration fixtures)_ | Landed Dec 9–14 (`mono#4473`, `#4474`) with 0 production callers outside `work-db` tests.                                                                                                                                                                                                                                                               | Is automatic merge-policy wiring still actively queued on the near-term roadmap, or was this superseded by `merge-intent-review`?                                                                                                                                                                                                                        |
| **9. Screenshot capture harnesses compiled into production `Boss.app` & `BossIOS.app`**                            |                                          **26,149** Swift capture lines _(24,612 in `app-macos/Sources`, 1,537 in `app-ios/Sources`)_ + **24,264** Rust capture lines | `app-macos/Sources` mixes **two** capture architectures (`Sources/ComponentCapture/*` [62 files, 8.1k lines] and top-level `Sources/*Capture*.swift` [81 files, 16.4k lines]) directly into the production `Boss.app` compile unit (~15% of `app-macos` non-test Swift).                                                                                | Can `app-macos` standardize on one capture harness (`ComponentCapture`) and move all `*Capture*.swift` targets out of the production `Boss.app` target into a dedicated capture-only binary?                                                                                                                                                             |

---

## 6. Staying small: evaluating the hourly duplicate-code job and keeping LOC down

### 6.1 Verdict on the paused hourly deduplication automation

**Keep the hourly `"Look for duplicate (or near-duplicate) code..."` automation permanently disabled in its hourly micro-refactor form.** Measured against Boss's pipeline economics and historical incident data, small hourly deduplication runs lose on four independent axes:

1. **Net code-size math is neutral or positive:** Factoring a 15–30 line near-duplicate across 2–3 files into a shared helper typically adds a `pub(crate)`/`pub` signature, doc comment, imports/re-exports, parameter struct or trait bound, and dedicated unit tests (+35–80 lines) to remove 20–40 lines at call sites. When the helper crosses crate boundaries under mono's small-crate policy, it can even spawn a new micro-crate (+4 manifest/build files), which is how `grok-home-retention`, `agy-home-retention`, and `codex-rollout-retention` proliferated without net shrinkage.
2. **Pipeline and merge cost dwarfs a 25-line cleanup:** Per [token-consumption-reduction-2026-11-19.md](token-consumption-reduction-2026-11-19.md), an average Boss PR consumes **~30M tokens** (only ~26% writing the code; ~74% in pre-merge review batches, review guides, revisions, post-merge review, and follow-ups), plus ~11 minutes of remote Bazel CI, a serialized Trunk/merge-queue slot, and merge-conflict churn against active feature branches. Hourly phase-1 triage alone runs 24 agent dispatches/day even when skipping.
3. **Cadence faster than merge latency causes deterministic duplicate collisions:** As documented in [automation-duplicate-work-2026-07-14.md](automation-duplicate-work-2026-07-14.md), `main` only changes when a PR _merges_ (~8h overnight latency). Firing hourly (or across two overlapping automations — note `automation-dedup` at `tools/boss/engine/automation-dedup/src/lib.rs:55-58` still scopes fingerprints _only within a single `source_automation_id`_) causes workers to re-scan the same `main` commit and attack the same local hotspot repeatedly (e.g., `extract_pr_number` hit by 5 separate PRs in 10 days: `mono#1797`, `#1820`, `#1833`, `#1963`, `#1966`).
4. **Tactical clone-hunting cannot see architectural repetition:** Triage workers instructed to file _"a single, concrete, actionable task right now"_ pick tiny 1–2 file lexical clones and never tackle the structural sources of bloat (`work-db` mappers/wrappers, 7-layer RPC plumbing, dead `pub` APIs, or migration compaction).

### 6.2 A better form: weekly net-negative structural sweeps + dead-export hygiene

Replace the hourly micro-dedup job with **two low-frequency, high-threshold mechanisms**:

1. **Weekly (or twice-weekly) net-negative consolidation automation (`0 3 * * 0`, `open_task_limit = 1`):**
   - **Hard threshold in the standing instruction:** _"Propose a task ONLY if a single coherent PR (≤45 non-deleted files) will delete **at least 300 net production lines** (or **≥500 net total lines**) with `jj diff --stat` proving `deletions - insertions ≥ 300` in non-test code. Never extract a helper that removes fewer than 100 net lines. Prioritize: (a) unreferenced `pub` items and orphaned modules/RPCs, (b) adopting an existing repo pattern (`sql_table_mapper!`, `define_rpcs!`, `driver-home-retention`, `Cargo.lock` crate) across remaining sites, or (c) folding single-consumer micro-crates."_
   - **Cross-automation dedup fix:** Widen `boss-engine-automation-dedup` from per-`source_automation_id` to **per-product** across all open automation tasks and open `boss/*` PR file sets so sibling maintenance automations cannot collide.
2. **Automated dead-`pub` & unwired-crate CI/audit report (deterministic, zero LLM tokens):**
   - Run a deterministic script (or `checkleft` informational/ratchet check) weekly that flags: (a) non-`testonly` `rust_library` crates with 0 incoming non-test Bazel deps older than 14 days, (b) `FrontendRequest`/`FrontendEvent`/`.proto` RPCs with 0 client references, and (c) `pub` items in `tools/boss` with 0 external crate references (candidates for `pub(crate)` so `rustc`'s `dead_code` lint polices them automatically).

### 6.3 Simple measure of code size over time

Track **three numbers per merge to `main`** (computable in `<2 seconds` from tracked files, no compiler invocation needed):

1. **Primary metric — Non-comment, non-blank Production SLOC (`prod_code_sloc`) by language (Rust, Swift, Python/JS):** Excludes `tests/`, `*_tests/`, `#[cfg(test)]`, `*-test-support`, `*-fixtures`, `*Capture*.swift`, comments (`//`, `/*`), and blank lines. Comment lines shouldn't be penalized (good invariant comments prevent bugs), and test volume is governed separately. Currently **`718,151` Rust `prod_code_sloc` repo-wide (`644,906` in `tools/boss`)** (`measured`).
2. **Monolith concentration budget — Top-3 crate `prod_code_sloc` (`work-db`, `core`, `app`):** Tracks whether new features are landing in focused leaf crates or regrowing the critical-path monoliths (`work-db` is currently 216.9k physical prod lines; `core` 90.0k; `app` 79.0k).
3. **PR net-delta tag (`net_prod_sloc_delta`):** Recorded on merged PRs and summarized weekly (`gross added`, `gross deleted`, `net prod_code_sloc`, and `workspace crate count`) so a 7-day trend immediately shows whether maintenance deletions are offsetting feature growth.

---

## 7. Proposed follow-up changes (each one PR)

Ordered by **lines removed relative to risk and review effort**. Items under ~500 lines are omitted unless trivially safe. Note that `CHECKS.yaml`'s 45-file `change/file-count` limit counts **non-deleted** files only (pure file deletions are free), and multi-crate mechanical consolidations qualify for the documented mechanical-refactor protocol where needed; large horizontal migrations (`define_rpcs!`, `work-db` query helpers) are scoped below into self-contained single-PR slices that each stay under 45 modified files.

|   Rank | Single-PR Change                                                                                                                                                                                                                             |                                                                               Est. Lines Removed | Epistemic Label                                                | Risk / Review Effort                                                                                                                                        | Scope & Notes                                                                                                                                                                                                                                                        |
| -----: | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -----------------------------------------------------------------------------------------------: | -------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
|  **1** | **Delete orphaned `blocked-pr-diagnosis` crate and broken `checkleft_package` crate (+ unbuilt `checkleft/examples/*`)**                                                                                                                     |                                                                     **~2,790** _(1,649 + 1,143)_ | `measured`                                                     | **Trivial / Near-zero risk** (pure deletions + 2 lines removed from root `Cargo.toml`)                                                                      | Zero incoming Bazel/Cargo/CI references anywhere in the repo. Stops workers from wasting future maintenance/conflict runs on `blocked-pr-diagnosis`.                                                                                                                 |
|  **2** | **Squash `work-db` historical migrations through early-Dec 2026 into `schema_baseline.rs`**                                                                                                                                                  |                                     **~15,000–19,000** _(~7.5k–9k prod + ~8k–10k upgrade tests)_ | `sampled` _(from 26,731 `measured` migration lines)_           | **Low-Medium risk / Medium review** (deterministic schema equivalence check against `RELEASED_SCHEMA` golden)                                               | Advance `SCHEMA_COMPATIBILITY_FLOOR` from `("1.0.707", 32)` to a Dec 2026 cutoff, keep squashed IDs in `SQUASHED_MIGRATION_IDS` (`apply: \|_\| Ok(())`), and delete integer-era v33..v60 bootstrap + ~200 one-off `migrate_*` functions and pre-floor upgrade tests. |
|  **3** | **Consolidate driver home retention: delete 3 `*-retention` wrapper crates, merge 4 hourly sweeps into 1 single-pass sweep (adding Kiro), and unify `bossctl homes`**                                                                        |                                       **~2,100** _(~880 prod + ~1,220 test, + 3 crates deleted)_ | `sampled` _(from 3,251 `measured` lines across 9 files)_       | **Low risk / Small review** (~18 modified/deleted files)                                                                                                    | Cuts hourly `work_executions` SQLite full-table page scans by 75% and closes Kiro's leaked `$TMPDIR/boss-kiro-homes` gap.                                                                                                                                            |
|  **4** | **Remove unshipped Boothby groundskeeper storage & mutation pre-image hooks (`work-db` + `protocol`) and drop dead `magic_wand_dispatches` table**                                                                                           |                                                             **~1,850** _(1,015 prod + 832 test)_ | `measured`                                                     | **Low risk / Small review** (~10 files)                                                                                                                     | Zero production callers in >2 months; removes dead per-mutation actor checks/clones across `updates.rs`, `workitems.rs`, `attentions.rs`, and `parking.rs`. _(Confirm Boothby is not actively resuming first.)_                                                      |
|  **5** | **Delete unimplemented stacked-change commands, `cube pr ensure`, `cube pr push`, and dead `changes` SQLite writes in `tools/cube`**                                                                                                         |                                                           **~1,900** _(~1,000 prod + ~900 test)_ | `measured`                                                     | **Low risk / Small review** (~12 files in `tools/cube` + dispatch caller flag check)                                                                        | Removes 6 `NotImplemented` CLI verbs, retired `pr ensure`/`pr push` (`325` prod lines), and stops leaking an unread `changes` row in `cube`'s SQLite DB on every Boss execution.                                                                                     |
|  **6** | **Delete dead Swift views, `GitHubContentFetcher`, and unused product input types in `app-macos`**                                                                                                                                           |                                                   **~2,300 Swift** _(~1,300 prod + ~1,000 test)_ | `measured`                                                     | **Trivial-Low risk / Small review** (~12 Swift files)                                                                                                       | Deletes 11 unrendered legacy badge `View` structs in `WorkCardBadges.swift` (~840 prod lines), `GitHubContentFetcher.swift` (227 prod lines + test file), `CommentHighlightOverlay.swift`, and 3 unused input structs in `Models+Products.swift`.                    |
|  **7** | **Deduplicate `work-db/src/test_support*` into `work-db-test-support` and move test-only helpers out of production `boss_work_db`**                                                                                                          |                  **~550 deleted** _(+ **1,689** lines removed from prod `work-db` compile unit)_ | `measured`                                                     | **Low risk / Small review** (~15 files)                                                                                                                     | Re-points `BUILD.bazel` `work_db_test_support` alias to `//tools/boss/engine/work-db-test-support`, eliminating the documented copy-paste overlap and shrinking production `work-db` builds.                                                                         |
|  **8** | **Prune dead JSON `FrontendRequest` (9) / `FrontendEvent` (16) variants, unused `protocol-client` `CoordinatorService` RPCs (3), and retired `protocol-spoke` messages/enums**                                                               |                                                         **~2,200** _(~1,070 prod + ~1,130 test)_ | `sampled`                                                      | **Low risk / Medium review** (~28 files across `protocol*`, `app`, `client-grpc`, `coordinator-chat`, `host-execution`)                                     | Verified 0 client senders/consumers across Rust and Swift; excludes the Dec 23 `NonBlockingReviewFindings` RPCs. _(Keep `reserved` numbers in `.proto` files to satisfy `proto/breaking` checkleft gate!)_                                                           |
|  **9** | **Remove discontinued `StdoutJsonl` & `OneTurnPerProcess` driver enum arms/tests and retire `CodexDriver(CodexProvider::Bedrock)` rollback harness**                                                                                         |                                                               **~950** _(~420 prod + ~530 test)_ | `sampled`                                                      | **Low risk / Small review** (~16 files; gate `CodexProvider::Bedrock` half on owner confirmation of the 20-family Bedrock OpenCode cutover)                 | Turns two runtime registration panics (`registry.rs:196-237`) into compile-time impossibility and drops legacy Codex Bedrock TOML/transcript normalizer paths.                                                                                                       |
| **10** | **Introduce `sql_table_mapper!`, `UpdateBuilder`, and `WorkDb::{query_opt, query_vec}` in `work-db` — Slice 1 (top 35 domain files + unify 11 `map_task*` & 21 `EXECUTION_COLUMNS` sites)**                                                  |                                                                        **~3,500–4,200** _(prod)_ | `sampled`                                                      | **Low-Medium risk / Medium review** (≤40 files in `work-db`; 100% covered by existing `work_db_test` + preserves struct-literal compile-time column checks) | First PR lands the 85-line macro/helper module in `work-db` and converts `mappers.rs`, `executions_runs.rs`, `dispatch/execution.rs`, `planner_runs.rs`, `automations.rs`, and top read modules.                                                                     |
| **11** | **Roll out `sql_table_mapper!` and `WorkDb::{query_opt, query_vec}` + `WriteAttribution` overload collapse — Slice 2 (remaining `work-db` modules)**                                                                                         |                                                                        **~3,850–4,750** _(prod)_ | `sampled`                                                      | **Low-Medium risk / Medium review** (1–2 mechanical PRs across remaining `work-db` modules)                                                                 | Completes the `work-db` query, row-mapper, dynamic filter, and `_as_actor`/`_with_provenance` overload cleanup.                                                                                                                                                      |
| **12** | **Sweep and delete/narrow 300+ zero-production-caller `pub` items across `work-db`, `core`, `app`, `driver`, `cube`, `checkleft`, and `lib/rust`**                                                                                           |                                              **~2,800–3,500** _(prod + dead transitive helpers)_ | `sampled` _(from 676 `measured` zero-prod-caller `pub` items)_ | **Low risk / Medium review** (split into 2 PRs ≤40 files each: `work-db` first, then `core`/`driver`/`cube`/`checkleft`/`lib/rust`)                         | Deletes the 75 completely unreferenced `pub` items outright and narrows test-only/crate-internal `pub` items to `#[cfg(test)]` / `pub(crate)` so `rustc` `dead_code` catches future drift automatically.                                                             |
| **13** | **Introduce declarative `define_rpcs!` / `RpcRequest` trait and migrate read/catalog RPCs — Slice 1 (`protocol`, `rpc-work-catalog`, `rpc-reporting`, `cli`)**                                                                               |                                                                                 **~3,500–4,300** | `sampled`                                                      | **Medium risk / Medium review** (~35 files; wire-tag parity verified by existing `frontend_event_wire_tests`)                                               | Preserves exact JSON wire tags for `app-macos` while deleting `unreachable!()` handler unpackings, `cli` `rpc_call!` wrappers, `request_contract` arms, and single-reply `FrontendEvent` variants for ~110 verbs.                                                    |
| **14** | **Complete `define_rpcs!` migration across remaining `engine/app` handlers and `bossctl` — Slice 2**                                                                                                                                         |                                                                                 **~6,000–7,200** | `sampled`                                                      | **Medium risk / Medium-High review** (1–2 PRs across `engine/app/src/app/*`, `protocol`, `bossctl`)                                                         | Finishes migrating the remaining ~170 `FrontendRequest` handlers and `bossctl` `.send_request(...)` match blocks.                                                                                                                                                    |
| **15** | **Cross-tool deduplication: extract `//lib/rust/test_git` & `//lib/rust/http_retry` (+ `backon`), share GitHub App JWT, and fold 3 log-rotation micro-crates into `boss-log-files`**                                                         | **~1,400–1,750** _(+ 4 crates deleted + drops duplicate 30.9k-LOC `checkleft_lib` build target)_ | `sampled`                                                      | **Low-Medium risk / Medium review** (~28 files across `lib/rust`, `checkleft`, `repobin`, `boss/http_retry`, `boss/backoff`, `boss/log-files`)              | Eliminates duplicated retry/JWT/`rustls`/`test_git` implementations across `boss` and `checkleft`, and collapses `jsonl-append`, `day-rotated-log`, and `log-rotation` into `boss-log-files`.                                                                        |
| **16** | **Adopt zero-compile-cost `Cargo.lock` crates (`axum` in `attachments`, `jiff`/`chrono` in `format_local`, `hashlink`/`moka` in `pr-diff`/`design-docs`, `tokio-util` `DelayQueue`, `pulldown-cmark` fence scanners, `shlex` in `repobin`)** | **~750–900** _(+ removes all 5 `unsafe libc` blocks in `format_local.rs` & drops `shell-words`)_ | `sampled`                                                      | **Low risk / Small-Medium review** (~18 files)                                                                                                              | Uses crates already compiled in `@mono_crates_rs` (`Cargo.lock`), adding zero compile time while deleting raw HTTP socket parsing, `unsafe` C time FFI, and O(N) cache eviction loops.                                                                               |
| **17** | **Unify `CoordinatorChat*` mirror types between `protocol` and `protocol-client` / `client-grpc`**                                                                                                                                           |                                                                                 **~1,200–1,800** | `sampled`                                                      | **Medium risk / Medium review** (~15 files across `protocol`, `coordinator-chat`, `client-grpc`, `app`)                                                     | Replaces 14 duplicated `CoordinatorChat*` structs and hand-written field-copy functions with one canonical domain representation + thin wire adapters.                                                                                                               |

### Realistic total reduction

- **From the 17 engineering cleanup PRs above (no feature cuts, no test-coverage cuts, no feature-flag removals):** **~50,000–62,000 lines removed (`sampled`)** — **~48,000–59,000 Rust lines** and **~2,300 Swift lines**, plus **10–14 fewer Cargo/Bazel crates** and removal of a duplicate 30.9k-line `checkleft_lib` compile target and 1.7k test-support lines from production `work-db`.
- **If combined with owner-approved scope decisions from Section 5:**
  - Retiring the 0%-traffic `kiro` driver (**-23,730 lines**), pruning external-only `checkleft` checks/annotators not needed by sibling repos (**-5,000 to -9,600 lines**), moving `hood` + `broker-robinhood` out of `mono` (**-3,455 lines**), dropping `auto-merge-policy` / `auto_merge` if superseded (**-3,459 lines**), and trimming low-usage cost/experiment/tracker surfaces (**-10,000 to -25,000 lines**, `guessed`) would add **~45,000–65,000 more lines**, bringing total realistic first-party reduction to **~95,000–127,000 lines** before the separate test-deletion and feature-flag cleanup projects run.
