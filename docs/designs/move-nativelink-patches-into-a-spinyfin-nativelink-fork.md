# Move NativeLink patches into a `spinyfin/nativelink` fork

- Date: 2026-12-16
- Status: proposed — design only, no implementation
- Scope: `spinyfin/mono` (`tools/remote-execution/nativelink/`, `.buildkite/`), `spinyfin/nativelink` (new fork of `TraceMachina/nativelink`)
- Related: [`tools/remote-execution/README.md`](../../tools/remote-execution/README.md), [`tools/remote-execution/nativelink/build-worker.sh`](../../tools/remote-execution/nativelink/build-worker.sh), [`tools/remote-execution/nativelink/release/README.md`](../../tools/remote-execution/nativelink/release/README.md), [`tools/remote-execution/runbooks/ci-worker-runbook.md`](../../tools/remote-execution/runbooks/ci-worker-runbook.md), [`docs/investigations/nativelink-macos-remote-execution.md`](../investigations/nativelink-macos-remote-execution.md)

Today `spinyfin/mono` carries ~527 KB of NativeLink modifications as ordered `.patch` files under [`tools/remote-execution/nativelink/patches/`](../../tools/remote-execution/nativelink/patches/) applied at build time onto NativeLink `v1.8.6`. This design replaces that patch stack with a maintained `spinyfin/nativelink` fork whose central bets are **one unified branch (`v1.8.6-spinyfin`) shared by both hub and workers** and **retiring per-patch `+marker...` version suffixes in favour of `<upstream>+spinyfin.<12-char-fork-sha>`**.

## Verdict

Maintain NativeLink source changes as real, reviewed git commits on a per-upstream-base branch (`v1.8.6-spinyfin`) in `spinyfin/nativelink`, with `v1.8.6-spinyfin` set as the fork's GitHub default branch so `cube` and agent sessions target it natively. Keep all deployment configuration (`hub.json5`, `worker-macos.json5`, `hosts.json`, `hub.json`), Apple Developer ID signing (`com.brianduff.nativelink`), the cross-host side-by-side canary, and the two independent Buildkite rollout gates in `spinyfin/mono`, which pins a single 40-character fork commit SHA in [`build-worker.sh`](../../tools/remote-execution/nativelink/build-worker.sh).

Unifying worker and hub patches onto one branch exposes workers to one previously hub-only runtime change: `GrpcStore` read/metadata deadlines and startup `GetCapabilities` compression negotiation from `grpc-wire.patch`. Open PR [mono#4932](https://github.com/spinyfin/mono/pull/4932) (asynchronous capability re-probing after transient startup errors) **must** be included in the fork stack before rolling out a fork-built worker binary so a worker starting while the hub restarts never latches uncompressed transfers for its process lifetime.

## Goals

- Maintain all NativeLink Rust and Bazel modifications as real commits in `spinyfin/nativelink` with standard diffs, `git blame`, `git bisect`, and fork PR review instead of hand-regenerated diff-of-diff `.patch` files.
- Build mono's worker and hub binaries from a single pinned `spinyfin/nativelink` commit SHA (`NATIVELINK_COMMIT`) rather than fetching `TraceMachina/nativelink` and applying ordered patch subsets.
- Run NativeLink's own `rustfmt`, `clippy`, unit, and integration suites on every fork PR in Buildkite (Linux and macOS), explicitly gating on the integration targets mono's hub and worker releases require (`bytestream_server_test_test`, `zstd_store_test_test`, `size_partitioning_store_test_test`, `store_trait_test_test`, and the worker staging/recovery suites).
- Preserve meaningful binary version identity, version-drift alerting (`worker-slots-exporter.py`, `nl-hub-version-drift`), macOS Developer ID / `LC_UUID` separation, the mandatory cross-host side-by-side hub canary, and the independent Buildkite worker and hub approval gates with zero change to live deployment mechanics.
- Make `spinyfin/nativelink` leasable through `cube` and workable by agents under a dedicated Boss product (`nativelink`), with an explicit pre-dispatch checklist of manual repo-owner setup steps.

## Non-goals

- **Changing live hub or worker deployment behaviour.** `controller.py`, `install.py`, `hub_install.py`, `bundle.py`, `hosts.json`, `hub.json`, `release-probe`, and the Buildkite approval blocks keep their exact archive layout, preflights, 300-second ByteStream watch window, and automatic rollback. The first fork-built binary rolls out through this unchanged path.
- **Moving mono deployment configs, signing credentials, or monitoring into `spinyfin/nativelink`.** `hub.json5`, `worker-macos.json5`, `headcrash-worker/worker.json5`, `macos-worker-info.plist`, `com.brianduff.nativelink` Developer ID signing, `worker-slots-exporter.py`, and Grafana/Prometheus rules stay in `spinyfin/mono`.
- **Upgrading past NativeLink 1.8.6 during cutover.** Cutover stays pinned to the `v1.8.6` base (`37f3b206a8e6d55613abae2b18a0665fff24e096`) so source-tree equivalence is exact and verified before any upstream rebase happens.
- **Publishing prebuilt NativeLink binaries from `spinyfin/nativelink` GitHub Releases.** Linux binaries link the worker fleet's Ubuntu 26.04 `libc` (so `.local` mDNS names resolve; upstream's static musl release cannot resolve `rbe.local`) and macOS binaries require mono's Developer ID signing and `LC_UUID` stamping, so `flunge/mono` continues building the release bundles from pinned fork source.

---

## Verified inventory at current `HEAD`

Inspecting [`tools/remote-execution/nativelink/`](../../tools/remote-execution/nativelink/) at `2b50d7e2` ([mono#5020](https://github.com/spinyfin/mono/pull/5020)) surfaces four concrete baseline facts that shape the migration:

1. **Patch count and role filtering.** `tools/remote-execution/nativelink/patches/` currently contains **15 `.patch` files** (511,800 bytes, 12,642 lines) and **4 `.md` rationale files** (15,240 bytes), plus [`workload-metrics.md`](../../tools/remote-execution/nativelink/workload-metrics.md) outside `patches/`, representing **12 logical patch units** on top of `v1.8.6` (`37f3b206a8e6d55613abae2b18a0665fff24e096`). Today [`build-worker.sh`](../../tools/remote-execution/nativelink/build-worker.sh) filters `PATCHES` by `(platform, role)` into **three distinct source trees**:
   - `worker` on `Darwin` (4 patches): `rules-rust-objcopy`, `macos-clonefile-executables`, `stale-entry-recovery`, `local-network-probe` → reports `1.8.6+macos-clonefile.stale-entry.local-network`.
   - `worker` on `Linux` (2 patches): `rules-rust-objcopy`, `stale-entry-recovery` → reports `1.8.6+stale-entry`.
   - `hub` on `Linux` (12 patches): `rules-rust-objcopy`, `compressed-upload-restart`, `duration-histogram-buckets`, `zstd-at-rest-{config,store,tests,wire}`, `size-partitioning-wire`, `compressed-upload-flow-control`, `shard-wire`, `grpc-wire`, `workload-metrics` → reports `1.8.6+compressed-restart.duration-buckets.zstd-at-rest.size-partitioning.compressed-flow.shard-wire.grpc-wire.workload-metrics` (122 characters).
2. **Cross-patch overlap across roles.** Across all 15 `.patch` files on `main`, only one file is touched by both a worker patch and a hub patch: `nativelink-util/src/fs.rs`, where `zstd-at-rest-store.patch` adds `FileSlot::from_std` at line 44 and `macos-clonefile-executables.patch` adds `#[cfg(target_os = "macos")] pub async fn clonefile_many` at line 362. All 15 patches apply cleanly in sequence onto `37f3b206a8e6d55613abae2b18a0665fff24e096` with zero hunk conflicts.
3. **Compile-time coupling to mono's `hub.json5`.** `compressed-upload-flow-control.patch` adds `include_str!("data/mono-hub.json5")` inside `nativelink-service/tests/bytestream_server_test.rs`, and `build-worker.sh` copies `tools/remote-execution/nativelink/hub.json5` into `nativelink-service/tests/data/mono-hub.json5` only when `--role hub` runs. Without a checked-in `nativelink-service/tests/data/mono-hub.json5` in `spinyfin/nativelink`, standalone fork CI fails to compile `bytestream_server_test_test`.
4. **In-flight NativeLink PRs in `spinyfin/mono` (checked 2026-12-16):**
   - [mono#4932](https://github.com/spinyfin/mono/pull/4932) (_Fix NativeLink gRPC compression retries and proxy regressions_) updates `grpc-wire.patch` so `GrpcStore` retries pre-payload read failures and re-probes `GetCapabilities` once per minute after transient startup errors instead of latching identity transfers until process restart.
   - [mono#5021](https://github.com/spinyfin/mono/pull/5021) (_Correct NativeLink eviction accounting and remove the recurring cache walk_) adds `cache-events-{core,stores,tests}.patch` and `cache-events.md` (its `filesystem_store.rs` hunks end at line 1084 and resume at line 1914, non-overlapping with `stale-entry-recovery.patch` at lines 1768–1882) alongside `hub.json5`, `worker-slots-exporter.py`, and Grafana dashboard updates.
   - [mono#4621](https://github.com/spinyfin/mono/pull/4621) (_Add CAS-only shard role for ethicsgradient_) touches only `tools/remote-execution/nativelink/release/` and `cas-server/` with no `.patch` edits.

---

## Alternatives considered

### A. Separate fork branches (or tags) per role (`v1.8.6-spinyfin-worker` vs. `v1.8.6-spinyfin-hub`)

Mirror today's `PATCHES` role filter in git by maintaining two branches on top of `v1.8.6` — one carrying the 4 worker commits and one carrying the 12 hub commits — and pinning two commit SHAs in `build-worker.sh`.

**Rejected.** NativeLink upstream has a single `//:nativelink` binary whose runtime role is selected strictly by JSON5 configuration (`servers` vs. `workers`). Maintaining two diverging branches reintroduces the exact cherry-pick and rebase duplication the fork is meant to eliminate whenever a shared build fix (`rules-rust-objcopy`), store fix (`filesystem_store.rs`), or transport fix (`grpc_store.rs`) applies to both roles. Worse, `cube` and Boss products bind one repository default branch per repo pool (`cube` enforces single-base-branch PRs against `RepoRecord.main_branch`), so agents could not open normal PRs against two active default branches under one product. Keeping one unified branch requires verifying only one genuine cross-role interaction (`GrpcStore` in `grpc-wire`, resolved by [mono#4932](https://github.com/spinyfin/mono/pull/4932)).

### B. Encode feature markers in fork git tags (e.g. `v1.8.6+zstd-at-rest.size-partitioning...`) and pin tags in `mono`

Create an annotated git tag in `spinyfin/nativelink` after every merged fork PR listing active patch nicknames, and derive `nativelink --version` from `git describe --exact-match` on that tag.

**Rejected.** Today's hub version marker string is already 122 characters long (`135` with `cache-events`), and it fails the load-bearing property a version string exists to serve: **distinguishing two builds whose code actually differs**. When 15 commits edit existing patches over a month without adding a new marker token, different binaries report identical `--version` strings unless authors invent ad-hoc sub-markers (`grpc-wire-retry`). Meanwhile, pushing tags on every fork PR adds a mutable ref step outside normal PR merge without parallel precedent here: `checkleft` and `appoint` pin release tags only because external repos consume prebuilt release assets (`multitool.lock.json`), whereas `mono` fetches fork _source_ directly by immutable 40-character commit SHA. Once history lives in git, `<upstream>+spinyfin.<12-char-sha>` identifies the exact commit uniquely and `git log v1.8.6..<sha>` in `spinyfin/nativelink` enumerates every carried change.

### C. Move `build-worker.sh`, macOS Developer ID signing, and release bundling into `spinyfin/nativelink` CI

Have `flunge/nativelink` build signed `darwin-arm64.tar.gz` and `linux-x86_64.tar.gz` artifacts on every fork merge, reducing `spinyfin/mono` to a binary downloader.

**Rejected.** A NativeLink release bundle in mono ([`bundle.py`](../../tools/remote-execution/nativelink/release/bundle.py)) is not just the `nativelink` executable: it atomically packages `nativelink`, `release-probe` (a Rust crate in `mono`), rendered per-host worker configs from `hosts.json`, `hub.json5`, rendered `hub.env` from `hub.json`, `worker-slots-exporter.py`, `nativelink-hub-alerts.yaml`, and mono's `sign-boss-app.sh` verifier under one manifest SHA-256. Splitting binary compilation into `flunge/nativelink` would also require duplicating Boss's Apple Developer ID signing secrets (`BOSS_DEVELOPER_ID_*`) into a public fork's CI pipeline and baking `com.brianduff.nativelink` personal identifiers into the fork repository. Keeping release assembly, signing, and deployment in `flunge/mono` keeps all production credentials in one pipeline and preserves atomic `(binary + config + exporter + alerts)` rollback snapshots.

### D. Single unified fork branch `v1.8.6-spinyfin` pinned by commit SHA in `spinyfin/mono` — **chosen**

Maintain one linear branch per upstream release (`v1.8.6-spinyfin`, set as GitHub's default branch), run fork CI on every fork PR, and pin the 40-character fork commit SHA in `spinyfin/mono`'s `build-worker.sh` with `<upstream>+spinyfin.<12-char-sha>` version stamping.

---

## Chosen approach

### 1. Fork repository and branch model (`spinyfin/nativelink`)

- **Repository:** `https://github.com/spinyfin/nativelink` (GitHub fork of `TraceMachina/nativelink`, retaining upstream's FSL-1.1-Apache-2.0 `LICENSE` and all upstream release tags, including `v1.8.6` at `37f3b206a8e6d55613abae2b18a0665fff24e096`).
- **Branch naming and default branch:** One branch per adopted upstream base tag, named `v<upstream-version>-spinyfin` (initially `v1.8.6-spinyfin`). `v1.8.6-spinyfin` is configured as the repository's **GitHub default branch** so `cube repo ensure`, `cube workspace lease`, `cube workspace local-rebase`, `cube pr create`, and Boss merge polling operate against it with zero special-case branch overrides (`cube` detects `main_branch` via `git ls-remote --symref origin HEAD` at `tools/cube/src/app/repo.rs:725`).
- **Unified tree across roles:** `v1.8.6-spinyfin` carries all carried NativeLink commits (toolchain fix, worker fixes, and hub fixes) in a single linear commit graph. Mono pins one `NATIVELINK_COMMIT` SHA for both `--role worker` and `--role hub`.
- **Rationale preservation (commit messages + `SPINYFIN_PATCHES.md`):**
  - Every ported commit carries the full problem/root-cause narrative from its `.patch` header (and any companion `.md` file under `patches/`) in its git commit message body so `git log -p` and `git blame` are self-explanatory.
  - The fork root adds `SPINYFIN_PATCHES.md`: a concise, maintained ledger table of every divergence carried above the upstream base tag (`area`, `introducing commit / PR`, `why carried`, `upstream issue / PR`, and `drop condition on upstream upgrade`). Operational host/Grafana/capacity documentation (such as [`tools/remote-execution/nativelink/workload-metrics.md`](../../tools/remote-execution/nativelink/workload-metrics.md)'s Prometheus cardinality and dashboard notes) stays in `spinyfin/mono`.
- **Clean separation from mono host/signing identity:** `spinyfin/nativelink` contains no `com.brianduff.nativelink` identifiers, host names, or Apple team IDs. Mono's `build-worker.sh` continues applying its three local build-time stamps onto the checked-out fork commit:
  1. `BUILD.bazel` `version = "${reported_version}"` on `//:nativelink`.
  2. Darwin `macos_metadata.py embed-build` (`__TEXT,__info_plist` linker input from `macos-worker-info.plist`) and the post-test Developer ID rebuild appending `NATIVELINK_DEVELOPER_ID` (`__DATA,__nlsign`) verified by `macho_uuid.py check`.
  3. Hub `cp hub.json5 nativelink-service/tests/data/mono-hub.json5` before `bazel test`, overriding the fork's default fixture with mono's live `hub.json5`.

### 2. Release identity, version strings, gates, and drift metrics

We **retire per-patch `+marker...` suffixes** and standardize `nativelink --version` across both worker and hub builds on:

```text
nativelink <NATIVELINK_VERSION>+spinyfin.<12-char-NATIVELINK_COMMIT>
```

For example: `nativelink 1.8.6+spinyfin.a1b2c3d4e5f6`.

How every downstream consumer of version identity behaves under this format:

| Surface                                                                                                                 | Current behaviour                                                                                                                                                                                                                                                                                         | Fork-cutover behaviour                                                                                                                                                                                                                                                                                                                  |
| ----------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `build-worker.sh` (`NATIVELINK_REPOSITORY`, `NATIVELINK_VERSION`, `NATIVELINK_COMMIT`)                                  | Pins `TraceMachina/nativelink`, `1.8.6`, `37f3b206...`, and assembles `reported_version` from `PATCHES` markers per `(role, platform)`.                                                                                                                                                                   | Pins `https://github.com/spinyfin/nativelink.git`, `1.8.6`, `<40-char-fork-sha>`, and sets `reported_version="${NATIVELINK_VERSION}+spinyfin.${NATIVELINK_COMMIT:0:12}"` for all roles/platforms. Asserts built (and signed Darwin) binary `--version` equals `nativelink ${reported_version}`.                                         |
| Checkout reuse verification in `build-worker.sh` (`expected_diff` vs. `applied_diff`)                                   | Verifies `HEAD == NATIVELINK_COMMIT`, cleans any interrupted `NATIVELINK_DEVELOPER_ID` stamp, and asserts `git diff HEAD` equals `PATCHES` + `stamp_version`.                                                                                                                                             | Same fail-closed check without `PATCHES`: asserts `HEAD == NATIVELINK_COMMIT`, cleans any leftover `NATIVELINK_DEVELOPER_ID` stamp, and asserts `git diff HEAD` equals `stamp_version` alone (`BUILD.bazel` version + Darwin `Info.plist` rule + hub `mono-hub.json5` override).                                                        |
| `.buildkite/steps/nativelink-release.sh` recipe cache key                                                               | SHA-256 over `build-worker.sh`, `hub.json5`, `macos-worker-info.plist`, `release/macos_metadata.py`, and `patches/*.patch`.                                                                                                                                                                               | SHA-256 over `build-worker.sh` (which embeds `NATIVELINK_COMMIT`), `hub.json5`, `macos-worker-info.plist`, and `release/macos_metadata.py`.                                                                                                                                                                                             |
| Buildkite release bundle version (`NATIVELINK_RELEASE_VERSION`) & approval gates                                        | `<buildkite-build-number>-<40-char-mono-commit>` on both **"Roll out NativeLink `<version>`?"** and **"Roll out NativeLink hub `<version>`?"**.                                                                                                                                                           | **Unchanged.** A release bundle still versions the mono commit (binary + `hub.json5` + `hosts.json` + exporter + alerts), keeping `bundle.py`, `release-state.json`, `hub-release-state.json`, and rollback directory names 100% compatible. Build logs and `hub_install.py preflight` print `nativelink 1.8.6+spinyfin.<12-char-sha>`. |
| Version-drift metrics (`worker-slots-exporter.py`, `nl-hub-version-drift`)                                              | Compares `nativelink_hub_running_release_build_number` (matched by binary SHA-256 against `hub-release-state.json`) with `release-latest-{built,approved}.json` build numbers; exports `binary_version` label on `nativelink_hub_version_info` and `nativelink_hub_latest_{built,approved}_release_info`. | **Metric names, PromQL expressions, and 6h/24h alert thresholds unchanged.** `binary_version` label cleanly shortens from 122+ chars to `1.8.6+spinyfin.<12-char-sha>`.                                                                                                                                                                 |
| Manual `hub.json5` sync guard in `tools/remote-execution/README.md` & `tests/config_test.sh`                            | `grep -q 'zstd-at-rest.size-partitioning'` prevents copying zstd `hub.json5` onto a pre-zstd binary.                                                                                                                                                                                                      | Updated to `grep -qE 'zstd-at-rest\.size-partitioning\|\+spinyfin\.'` so manual sync works safely both on the currently running pre-cutover zstd hub and on every fork-built hub while still rejecting unpatched upstream binaries.                                                                                                     |
| `tests/config_test.sh` & Runbooks (`README.md`, `release/README.md`, `ci-worker-runbook.md`, `linux-agents-runbook.md`) | `config_test.sh` parses `PATCHES` and requires `README.md` to quote three role-specific `+marker...` strings.                                                                                                                                                                                             | `config_test.sh` validates `NATIVELINK_REPOSITORY="https://github.com/spinyfin/nativelink.git"`, `NATIVELINK_VERSION`, 40-hex `NATIVELINK_COMMIT`, and requires `README.md` to name `${NATIVELINK_VERSION}+spinyfin.${NATIVELINK_COMMIT:0:12}` and `${NATIVELINK_COMMIT}`. Runbooks update to match.                                    |

### 3. Fork CI (`flunge/nativelink`) and standalone `hub.json5` test fixture

- **Disabling inherited GitHub Actions:** Upstream NativeLink `v1.8.6` carries 25 `.github/workflows/*.yaml` files (Nix, LRE, cloud canary, clusterfuzz, container publishing). Rather than deleting upstream `.github/workflows/` (which creates needless merge conflicts on every upstream rebase), **disable GitHub Actions at the `spinyfin/nativelink` repository settings level** so Buildkite (`flunge/nativelink`) is the sole CI check provider.
- **Standalone `mono-hub.json5` fixture:** Commit `nativelink-service/tests/data/mono-hub.json5` in `spinyfin/nativelink`, seeded from `spinyfin/mono`'s `tools/remote-execution/nativelink/hub.json5`. This lets `//nativelink-service:integration_tests/bytestream_server_test_test` (`hub_compressed_bytestream_round_trip`) compile and run standalone on every fork PR. In `spinyfin/mono`, `build-worker.sh --role hub` overwrites that path with mono's live `hub.json5` before running `bazel test`, preserving single-source-of-truth verification against mono's actual deployed config without requiring manual dual-repo edits unless a store schema field changes.
- **Fork Buildkite pipeline (`.buildkite/pipeline.yml` + `.buildkite/steps/ci.sh`):**
  - NativeLink's `.bazelrc` already enables `@rules_rust//rust:defs.bzl%rustfmt_aspect` and `@rules_rust//rust:defs.bzl%rust_clippy_aspect` on all builds.
  - **Linux step (`linux`, `bazel-any` queue, `os: linux`):** runs `bazel test -c opt //:nativelink //:nativelink_test` plus all integration/unit suites mono gates on:
    - `//nativelink-service:integration_tests/bytestream_server_test_test`
    - `//nativelink-service:integration_tests/cas_server_test_test`
    - `//nativelink-service:integration_tests/ac_server_test_test`
    - `//nativelink-service:integration_tests/ac_server_workload_metrics_test_test`
    - `//nativelink-store:integration_tests/zstd_store_test_test`
    - `//nativelink-store:integration_tests/size_partitioning_store_test_test`
    - `//nativelink-store:integration_tests/shard_store_test_test`
    - `//nativelink-store:integration_tests/grpc_store_test_test`
    - `//nativelink-store:integration_tests/grpc_wire_test_test`
    - `//nativelink-store:integration_tests/compression_store_test_test`
    - `//nativelink-store:integration_tests/filesystem_store_test_test`
    - `//nativelink-store:unit_test`
    - `//nativelink-util:integration_tests/store_trait_test_test`
    - `//nativelink-util:integration_tests/metrics_test_test`
    - `//nativelink-util:integration_tests/workload_metrics_test_test`
    - `//nativelink-util:integration_tests/workload_admission_test_test`
    - `//nativelink-scheduler:integration_tests/workload_completion_test_test`
    - `//nativelink-scheduler:integration_tests/execution_active_count_test_test`
    - `//nativelink-scheduler:integration_tests/simple_scheduler_state_manager_test_test`
    - `//nativelink-scheduler:integration_tests/worker_running_operations_report_test_test`
    - `//nativelink-config:integration_tests/json5_test_test` and `//nativelink-config:unit_test`
    - `//nativelink-worker:integration_tests/running_actions_manager_test_test` (with `--test_arg=download_to_directory --test_arg=variant --test_arg=forget_if_missing`, avoiding upstream's process-control tests that fail inside host CI sandboxes, per `build-worker.sh:138-140`)
    - _(plus `//nativelink-store:integration_tests/cache_events_test_test` and `//nativelink-util:integration_tests/cache_size_metrics_test_test` once [mono#5021](https://github.com/spinyfin/mono/pull/5021) lands)._
  - **macOS step (`darwin`, `macos-arm64` queue):** runs `bazel test -c opt //:nativelink //nativelink-util:integration //nativelink-worker:integration`.
  - **Local Bazel execution in fork CI:** just like `nativelink-release.sh` in mono, fork CI steps pass SSD `--output_user_root` and `--max_idle_secs=300` startup flags and build locally on the Buildkite agent (never sending untrusted NativeLink compiler/test actions to the live NativeLink hub they could be modifying, and never loading signing or deploy secrets).

### 4. End-to-end change workflow, canary placement, and approval gates

```mermaid
flowchart LR
  A["1. Fork PR (spinyfin/nativelink -> v1.8.6-spinyfin)"] --> B["Fork Buildkite CI (Linux + macOS suites, rustfmt, clippy)"]
  B --> C["Merge Fork PR (mints immutable fork SHA)"]
  C --> D["2. Mono Pin-Bump PR (NATIVELINK_COMMIT + config/dashboards/alerts)"]
  D --> E["Side-by-Side Canary on headcrash (required before review if hub-affecting)"]
  D --> F["Mono Pre-Merge CI (nativelink-verify-linux/darwin + config_test + release_test)"]
  E --> G["Merge Mono PR to main"]
  F --> G
  G --> H["3. Mono Release Build (darwin-arm64 signed + linux-x86_64 bundles)"]
  H --> I["Gate: Roll out NativeLink workers?"]
  H --> J["Gate: Roll out NativeLink hub?"]
```

A typical NativeLink feature or bug fix spans two small, focused PRs:

1. **Fork PR (`spinyfin/nativelink`, product `nativelink`):**
   - Implement the Rust/Bazel change and unit/integration tests on a branch off `v1.8.6-spinyfin`, update `SPINYFIN_PATCHES.md` (and `nativelink-service/tests/data/mono-hub.json5` if adding new required hub config fields), and open a PR against `v1.8.6-spinyfin`.
   - `flunge/nativelink` CI runs Linux and macOS compilation, `rustfmt`, `clippy`, and integration tests.
   - **No live `headcrash` canary is required to merge a fork PR.** Merging to `spinyfin/nativelink` ships nothing to any host, and running a canary before the fork PR merges would test a pre-merge SHA that changes on squash/rebase merge — breaking the canary rule's requirement that `main`'s release artifact match the exact canary binary SHA-256.
2. **Mono pin-bump PR (`spinyfin/mono`, product `boss`):**
   - Bump `NATIVELINK_COMMIT` in `tools/remote-execution/nativelink/build-worker.sh` to the merged `v1.8.6-spinyfin` commit SHA, update `tools/remote-execution/README.md`'s version pin line (enforced by `config_test.sh`), and include any coupled `hub.json5`, `worker-macos.json5`, `worker-slots-exporter.py`, Grafana dashboard, or alert changes in the **same** mono PR.
   - **How the mandatory side-by-side hub canary applies across the two repos:**
     - **Any mono PR that changes hub runtime behaviour** — whether by bumping `NATIVELINK_COMMIT` across commits that touch hub-exercised crates (`src/`, `nativelink-config/`, `nativelink-service/`, `nativelink-store/`, `nativelink-scheduler/`, `nativelink-util/`) or by editing `hub.json5` / `hub.json` — **must perform and report the cross-host side-by-side canary on `headcrash` before requesting review**, following [`release/README.md` ("Validate the candidate before review")](../../tools/remote-execution/nativelink/release/README.md#validate-the-candidate-before-review) verbatim (alternate ports `51051`/`51061`/`127.0.0.1:51071`, isolated temp `NL_HUB_DATA`, off-host worker and real `spinyfin/mono` Bazel build over Tailscale/LAN with `--remote_cache_compression` and a multi-hundred-MiB poorly compressible upload, zero ByteStream errors in the complete candidate log, and recorded `hub/nativelink` + `hub.json5` SHA-256 digests).
     - **Worker-only fork pin bumps** — where `git diff <old-fork-sha>..<new-fork-sha> --name-only` in `spinyfin/nativelink` touches only `nativelink-worker/` or fork-only CI/docs (`SPINYFIN_PATCHES.md`, `.buildkite/`, `.cube/`, `AGENTS.md`) and `hub.json5` is unchanged — cite that `git diff --name-only` evidence in the mono PR body and do not require a hub canary. Because `NATIVELINK_COMMIT` still changed, `main` will build a new hub binary with the new `--version` string; either leave the hub unapproved until the next hub change (note: `nl-hub-version-drift` alerts after 24h behind `release-latest-built.json`, so in normal practice approve the no-op hub binary rollout during a quiet window or run the quick canary if deploying the hub too).
   - Mono pre-merge CI automatically selects `nativelink-verify-linux` and `nativelink-verify-darwin` (because `build-worker.sh` is under `tools/remote-execution/nativelink/`) and gates `checks` on both passing alongside `config_test` and `release_test`.
3. **Gated live rollout (`flunge/mono` on `main`):**
   - Merging the mono PR triggers `pipeline-nativelink-release.yml`, building signed `darwin-arm64.tar.gz` and `linux-x86_64.tar.gz` and recording `release-latest-built.json`.
   - The repo owner independently unblocks **"Roll out NativeLink `<version>`?"** (workers) and/or **"Roll out NativeLink hub `<version>`?"** (hub, after confirming the release manifest's `hub/nativelink` SHA-256 and `hub/hub.json5` bytes match the canary record).

### 5. Migration plan, equivalence proofs, and in-flight patch PRs

#### Step-by-step commit porting and byte-identity proof

To avoid both human copy-paste drift across 530 KB of diffs and GitHub PR squash-merging collapsing 15 patches into a single unreadable commit, we port the initial stack with a deterministic, Bazel-tested script (`tools/remote-execution/nativelink/port_patches_to_fork.py`) before branch protection locks direct fast-forward pushes on `v1.8.6-spinyfin`:

1. **Resolve pre-cutover in-flight PRs:**
   - **Merge [mono#4932](https://github.com/spinyfin/mono/pull/4932) (`grpc-wire` retries and 1-minute capability re-probe) first** (or fold its updated `grpc-wire.patch` directly into the port). Without #4932, unifying `grpc-wire` into the worker binary creates a real regression risk if a worker starts while the hub is restarting.
   - If [mono#5021](https://github.com/spinyfin/mono/pull/5021) (`cache-events`) has already passed review and merged before cutover begins, `port_patches_to_fork.py` picks up its three patches in `PATCHES` order automatically; if #5021 is still in review at cutover freeze, it converts cleanly (see below).
2. **Generate the linear commit stack onto `v1.8.6` (`37f3b206a8e6d55613abae2b18a0665fff24e096`):**
   Apply every unique `.patch` in `build-worker.sh`'s exact order — `rules-rust-objcopy`, `macos-clonefile-executables`, `stale-entry-recovery`, `local-network-probe` (commits 1–4), followed by `compressed-upload-restart`, `duration-histogram-buckets`, `zstd-at-rest-{config,store,tests,wire}`, `size-partitioning-wire`, `compressed-upload-flow-control`, `shard-wire`, `grpc-wire`, `workload-metrics` (commits 5–15, plus `cache-events-{core,stores,tests}` as commits 16–18 if merged) — creating **one commit per `.patch` file** whose commit message preserves the `.patch` header prose and summarizes any linked `.md` rationale.
3. **Prove byte-identical source trees (enforced automatically by `port_patches_to_fork.py` and its offline Bazel test against `@nativelink_hub_source//file`):**
   Because today builds three role-filtered subsets while the fork unifies them into one branch, equivalence must be stated and checked on the exact tree dimensions where byte-identity holds:
   - **Invariant 1 (Full-stack byte identity):** `git rev-parse <port-tip>^{tree}` equals the git tree SHA produced by sequentially `git apply`-ing every unique `.patch` file in `PATCHES` onto `37f3b206a8e6d55613abae2b18a0665fff24e096` (**0 bytes different across all files**).
   - **Invariant 2 (Darwin worker checkpoint byte identity):** `git rev-parse <commit-4>^{tree}` equals the git tree SHA prepared by `build-worker.sh --role worker --prepare-only` on Darwin prior to `stamp_version`'s `BUILD.bazel` edit.
   - **Invariant 3 (Hub tree delta containment):** `git diff <today-hub-patch-tree> <port-tip> --name-only` equals **only** the worker-patch file set (`src/bin/nativelink.rs`, `nativelink-util/src/fs.rs`, `nativelink-util/tests/fs_test.rs`, `nativelink-store/src/filesystem_store.rs`, `nativelink-store/tests/filesystem_store_test.rs`, `nativelink-worker/src/running_actions_manager.rs`, `nativelink-worker/tests/running_actions_manager_test.rs`), and within `filesystem_store.rs` touches only `get_executable_hardlink_source` and `forget_if_missing`.
     Tag `<port-tip>` as `v1.8.6-spinyfin-port` in `spinyfin/nativelink` so that exact byte-verified boundary remains permanently addressable even after fork CI/housekeeping commits land on top.
4. **Land fork housekeeping via the first reviewed fork PR:**
   Open a normal PR on `spinyfin/nativelink` (above `v1.8.6-spinyfin-port`) adding `.buildkite/pipeline.yml`, `.buildkite/steps/ci.sh`, `.cube/setup.yaml`, `.cube/cleanup-bazel-output-base.sh`, `AGENTS.md`, `SPINYFIN_PATCHES.md`, and `nativelink-service/tests/data/mono-hub.json5`. Confirm `git diff v1.8.6-spinyfin-port..HEAD --name-only` contains _only_ those 7 added non-source files and that `flunge/nativelink` Buildkite CI passes on both Linux and macOS.
5. **Prove built-binary runtime equivalence at mono cutover:**
   Compiled Mach-O/ELF bytes will intentionally differ from pre-cutover binaries (different embedded `CARGO_PKG_VERSION` string, plus worker binaries now compiling the hub crates and `GrpcStore` changes). Before requesting review on the mono cutover PR:
   - Run the mandatory cross-host side-by-side canary on `headcrash` using **both** the fork-built candidate hub binary (`headcrash:51051/51061`) **and** a fork-built candidate Linux worker binary on an off-host worker (`empiricist`), exercising the unified worker's `GrpcStore` capability negotiation and 60s read deadlines alongside the hub's size-partitioned zstd CAS under a real mono Bazel build and 256 MiB poorly compressible upload.
   - Verify Darwin worker binary invariants via `nativelink-verify-darwin`, `macho_uuid.py check` (distinct signed vs. unsigned `LC_UUID`), and `macos_metadata.py verify` (`__TEXT,__info_plist`), followed by the existing one-host-at-a-time gated worker rollout (`local_network.py` `--tcp-probe`, `release-probe`, and `developer_tools.py` 100-executable assessment check).

#### Handling in-flight patch PRs at cutover time

- **Before mono cutover begins:** existing open PRs in `spinyfin/mono` ([mono#4932](https://github.com/spinyfin/mono/pull/4932), [mono#5021](https://github.com/spinyfin/mono/pull/5021), [mono#4621](https://github.com/spinyfin/mono/pull/4621)) continue normally; [mono#4621](https://github.com/spinyfin/mono/pull/4621) touches no `.patch` files and requires only a routine rebase if it lands after cutover.
- **At the start of the mono cutover task:** declare `tools/remote-execution/nativelink/patches/` frozen against new `.patch` merges. For any patch PR still unmerged at that point (for example, if [mono#5021](https://github.com/spinyfin/mono/pull/5021) is still open):
  1. Apply its `.patch` files directly onto a branch of `spinyfin/nativelink` (`git apply`), update `SPINYFIN_PATCHES.md`, and merge that fork PR through `flunge/nativelink` CI first.
  2. Rebase the open `spinyfin/mono` PR onto `main` after cutover, dropping its `tools/remote-execution/nativelink/patches/*` files and replacing them with a `NATIVELINK_COMMIT` bump in `build-worker.sh` alongside its mono config, exporter, and Grafana changes.

### 6. Upstream sync strategy and upstreaming candidates

#### Upstream sync cadence and branch-per-release procedure

- **Cadence:** Event-driven rather than tracking every upstream tag. Upgrade when a new upstream release fixes a relevant scheduler/worker/security bug or incorporates carried patches so fork divergence shrinks, with a **quarterly staleness check** if no event triggered an upgrade sooner.
- **Never force-push an active branch:** Keep `upstream` pointing at `https://github.com/TraceMachina/nativelink.git`. To adopt upstream `v<X.Y.Z>`:
  1. Push upstream tag `v<X.Y.Z>` to `spinyfin/nativelink`.
  2. Audit `SPINYFIN_PATCHES.md` against `git log v1.8.6..v<X.Y.Z>` and drop any commit whose fix **and** regression coverage are present upstream (for example, only drop `ZstdStore::register_health` forwarding once upstream forwards health registration, per `zstd-at-rest.md`).
  3. Create branch `v<X.Y.Z>-spinyfin` from `v<X.Y.Z>`, cherry-pick the remaining fork commits in order, update `SPINYFIN_PATCHES.md` (and `nativelink-service/tests/data/mono-hub.json5` if config schemas changed), and push `v<X.Y.Z>-spinyfin` so `flunge/nativelink` Buildkite CI validates it on Linux and macOS.
  4. Open the `spinyfin/mono` upgrade PR updating `NATIVELINK_VERSION="<X.Y.Z>"`, `NATIVELINK_COMMIT="<new-sha>"`, and any JSON5 config changes, and pass the cross-host side-by-side canary (candidate hub + candidate worker) before merging.
  5. After the mono PR merges, switch `spinyfin/nativelink`'s GitHub default branch to `v<X.Y.Z>-spinyfin` and run `cube repo reclone nativelink` on the Boss host so new cube leases branch from `v<X.Y.Z>-spinyfin`, leaving `v1.8.6-spinyfin` intact and read-only for historical commits and rollbacks.

#### Upstreaming candidate classification

| Carried unit (current `.patch`)                                                              | Disposition                                                                                            | One-line reason                                                                                                                                                                                                               |
| -------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `compressed-upload-restart`                                                                  | **Already upstream PR** ([#2891](https://github.com/TraceMachina/nativelink/pull/2891))                | Carried verbatim from open upstream PR #2891; drop as soon as upstream merges it.                                                                                                                                             |
| `zstd-at-rest-{config,store,tests,wire}`                                                     | **Upstream PR ([#2641](https://github.com/TraceMachina/nativelink/pull/2641)) + upstream 1 local fix** | Backported from #2641; submit our 15-line `ZstdStore::register_health` backend-forwarding fix upstream once #2641 lands.                                                                                                      |
| `stale-entry-recovery`                                                                       | **Upstream candidate (high)**                                                                          | Fixes a general cross-platform worker bug where missing files behind live `FilesystemStore` index entries poison action staging until worker restart.                                                                         |
| `compressed-upload-flow-control`                                                             | **Upstream candidate (high)**                                                                          | Fixes an HTTP/2 connection-window starvation deadlock under bounded store admission; upstreamable with a generic store test in place of `mono-hub.json5`.                                                                     |
| `macos-clonefile-executables`                                                                | **Upstream candidate (medium)**                                                                        | Clean batched `clonefile(2)` fix for macOS `dyld` `@loader_path` breakage ([#3137](https://github.com/TraceMachina/nativelink/issues/3137)); propose upstream if competing PRs #3138/#3191 stall or omit batch/relink repair. |
| `grpc-wire` (+ [mono#4932](https://github.com/spinyfin/mono/pull/4932))                      | **Upstream candidate (split)**                                                                         | Bounded `GrpcStore` read/metadata deadlines when `rpc_timeout_s == 0` are upstreamable immediately; `WireCompressionStore` stream relay can follow after #2641.                                                               |
| `size-partitioning-wire`                                                                     | **Upstream candidate (after #2641)**                                                                   | Natural extension forwarding #2641's `WireCompressionStore` and dual health indicators across `SizePartitioningStore` routes.                                                                                                 |
| `shard-wire`                                                                                 | **Upstream candidate (after #2641)**                                                                   | Natural extension forwarding #2641's `WireCompressionStore` through `ShardStore` weighted digest routing.                                                                                                                     |
| `duration-histogram-buckets`                                                                 | **Upstream candidate (low)**                                                                           | Adds 90/120/180/240s OTel histogram boundaries for 1–5 minute action/queue tails; small upstream PR if maintainers accept +3–4 bucket series.                                                                                 |
| `workload-metrics`                                                                           | **Split: upstream bugfix, keep taxonomy fork-only**                                                    | Removing `MemoryAwaitedActionDb`'s duplicate unbounded-digest `execution_completed_count` producer fixes a real upstream OTel 2,000-series overflow bug; `nl/v1/...` attribution stays fork-only.                             |
| `rules-rust-objcopy`                                                                         | **Do not upstream (transient pin fix)**                                                                | Patches NativeLink 1.8.6's pinned `hermeticbuild/rules_rust` archive (`d11dcf61`), which newer `rules_rust` versions already fix; drop when upstream bumps `rules_rust`.                                                      |
| `local-network-probe`                                                                        | **Keep fork-only**                                                                                     | `--tcp-probe <SocketAddr>` exists specifically for mono's macOS LaunchAgent `NEPathRule` Local Network privacy preflight (`release/local_network.py`).                                                                        |
| `cache-events-{core,stores,tests}` ([mono#5021](https://github.com/spinyfin/mono/pull/5021)) | **Keep fork-only initially**                                                                           | Metric names and `cache_type="cas_small\|cas_large\|ac"` labels target mono's Overview dashboard; revisit upstreaming generic `EvictingMap` mutation reasons after production bake.                                           |

### 7. Agent and tooling setup — explicit manual checklist for the repo owner

Complete these manual steps **before** dispatching any implementation task targeting `spinyfin/nativelink` (Entry 1 in `spinyfin/mono` can run before or in parallel with this setup; Entry 2 in `spinyfin/nativelink` requires all seven items below):

1. **Create the GitHub fork and branch, and disable GitHub Actions:**
   - Fork `TraceMachina/nativelink` into `spinyfin/nativelink` on GitHub (public, matching upstream's public GitHub fork constraint and allowing unauthenticated HTTPS fetches from `build-worker.sh` on CI/worker hosts).
   - Ensure tag `v1.8.6` (`37f3b206a8e6d55613abae2b18a0665fff24e096`) is present, create branch `v1.8.6-spinyfin` at that commit (or directly at the 15-commit stack output of Entry 1's `port_patches_to_fork.py`), and set **`v1.8.6-spinyfin` as the repository default branch** in GitHub Settings → General.
   - Disable GitHub Actions on `spinyfin/nativelink` so upstream's 25 workflows never run or post red checks:
     ```sh
     gh api repos/spinyfin/nativelink/actions/permissions -X PUT -F enabled=false
     ```
2. **Seed `v1.8.6-spinyfin` with the verified linear commit stack (once Entry 1 lands):**
   - Run Entry 1's `port_patches_to_fork.py` from a `spinyfin/mono` checkout against a local clone of `spinyfin/nativelink`, confirm all three git tree-hash proofs pass, push `v1.8.6-spinyfin` and annotated tag `v1.8.6-spinyfin-port` to `git@github.com:spinyfin/nativelink.git`.
3. **Verify GitHub credentials and app permissions:**
   - Confirm the Boss/cube host's SSH key (`git@github.com:spinyfin/nativelink.git`) and `gh` CLI / GitHub App installation have read/write contents and pull-request permissions on `spinyfin/nativelink` (if the GitHub App is scoped to selected repositories in `spinyfin` rather than all repositories, add `spinyfin/nativelink` in GitHub Org Settings → Installed GitHub Apps).
   - Confirm Buildkite's GitHub App in the `flunge` organization has access to `spinyfin/nativelink` for webhook registration and commit-status reporting.
   - **No new Buildkite secrets are needed:** `spinyfin/nativelink` CI runs unsigned tests only; keep `BOSS_DEVELOPER_ID_*` and `NATIVELINK_DEPLOY_*` scoped strictly to `flunge/mono`.
4. **Create the `flunge/nativelink` Buildkite pipeline:**
   - Register pipeline `nativelink` in the `flunge` Buildkite org pointing at `https://github.com/spinyfin/nativelink.git` (or SSH), default branch `v1.8.6-spinyfin`, reading steps from `.buildkite/pipeline.yml`, with PR builds, branch builds, and GitHub commit statuses enabled.
   - Once Entry 2 runs the first green Buildkite build on `v1.8.6-spinyfin`, enable GitHub branch protection on `v1.8.6-spinyfin` requiring `buildkite/nativelink/linux` and `buildkite/nativelink/darwin` and forbidding force-pushes.
5. **Register `nativelink` in `cube` on the Boss host:**
   - Run (after `v1.8.6-spinyfin` is set as GitHub's default branch so `cube` records `main_branch: v1.8.6-spinyfin`):
     ```sh
     cube repo ensure --origin git@github.com:spinyfin/nativelink.git
     cube repo info nativelink
     ```
   - Confirm `main_branch:` reads `v1.8.6-spinyfin` and `workspace_prefix:` reads `nativelink-agent-`. Note on `cube`'s pre-push `checkleft` gate (`tools/cube/src/app/checkleft_gate.rs:62`): `checkleft` exits `0` automatically in repositories with no `CHECKS.yaml`, so `cube pr create` / `cube pr update` works out of the box in `spinyfin/nativelink` without bootstrapping `repobin` or `rules_multitool`.
6. **Create the dedicated `nativelink` product in Boss:**
   - Run:
     ```sh
     boss product create --name nativelink --repo git@github.com:spinyfin/nativelink.git
     ```
   - **Routing note for task materialization:** Because this design project lives under mono's `boss` product (`git@github.com:spinyfin/mono.git`), and Boss products that own a repository reject cross-repo task overrides, **Entry 2 below (and all future fork tasks) must be filed/dispatched under the `nativelink` product**, while Entries 1, 3, 4, and 5 run in `spinyfin/mono` under the `boss` product.

### 8. Retirement of `patches/` and patch-apply plumbing

Retirement happens in two crisp steps separated by the cutover boundary:

1. **In the mono cutover PR (Entry 3):** Delete `PATCHES` and the `git apply` loop from `build-worker.sh` immediately when switching `NATIVELINK_REPOSITORY` to `spinyfin/nativelink` — **never** support a dual-mode `build-worker.sh` that can build from either patches or the fork. Also delete `tools/remote-execution/nativelink/rustfmt_repository.bzl` and `@nativelink_rustfmt` in the same PR, since fork CI runs `rustfmt_aspect` directly on every fork PR.
2. **In the immediate post-cutover cleanup PR (Entry 4):** Once Entry 3 merges to `main` and its `flunge/mono` release build produces verified `darwin-arm64.tar.gz` and `linux-x86_64.tar.gz` artifacts (and no open mono PR still references `patches/`), delete the entire `tools/remote-execution/nativelink/patches/` directory (~19 files, ~12.7k lines), Entry 1's temporary `port_patches_to_fork.py` script and test, and `@nativelink_hub_source` from `MODULE.bazel`. Add an explicit check in `tools/remote-execution/tests/config_test.sh` failing if `tools/remote-execution/nativelink/patches` or any `*.patch` file under `tools/remote-execution/nativelink/` reappears.
   - **Why deletion does not impair rollback:** Both worker rollbacks (`controller.py rollback`) and hub rollbacks (`hub_install.py` automatic rollback / `controller.py rollback-hub`) restore verified on-host snapshots (`release-snapshots/`) or retained Buildkite build artifacts (`nativelink-artifacts/<build>-<commit>/`); neither ever invokes `build-worker.sh` or reads `patches/` from `main`.

---

## Risks / open questions

- **Worker exposure to `GrpcStore` changes (`grpc-wire.patch`).** Unifying the branch puts `grpc-wire` into worker binaries for the first time. Two concrete effects occur on workers: (a) `FindMissingBlobs` and `ByteStream.Read` message waits gain a 60-second idle deadline instead of hanging up to the 600-second `max_download_timeout_s` (beneficial), and (b) `GrpcStore::post_init` probes `GetCapabilities` on the hub at worker startup. Mitigated by requiring [mono#4932](https://github.com/spinyfin/mono/pull/4932)'s 1-minute async capability re-probe in the fork stack before cutover and running a fork-built candidate worker inside Entry 3's cross-host canary.
- **Cold Bazel build duration on `flunge/nativelink` PRs.** A cold NativeLink Bazel compile + integration test run takes 15–25 minutes. Using the existing `bazel-any` (Linux) and `macos-arm64` queues with persistent host SSD `--disk_cache` / `--repository_cache` (via the same startup/cache flags `ci-env.sh` uses, minus remote execution) keeps incremental fork PR builds to ~2–5 minutes after the first warm build on each agent.
- **Drift between fork's `nativelink-service/tests/data/mono-hub.json5` and mono's `hub.json5`.** Because `build-worker.sh --role hub` in mono overwrites `nativelink-service/tests/data/mono-hub.json5` with mono's live `hub.json5` on every mono verification and release build, mono can never ship a `hub.json5` untested by `bytestream_server_test_test`. The fork's checked-in copy only needs updating when a fork PR removes or renames a JSON5 config field that the fixture uses, which fork CI catches immediately on that fork PR.
- **Cross-product coordination during two-step changes.** Agents working on a NativeLink feature must merge the fork PR (`nativelink` product) before opening or unblocking the mono pin-bump PR (`boss` product). Documenting this rule in both `spinyfin/nativelink/AGENTS.md` and `tools/remote-execution/README.md` — and linking prerequisite tasks across products when both are pre-filed — prevents workers from pinning unmerged fork branch SHAs.
- **Hub version-drift alert after worker-only fork bumps.** Because `NATIVELINK_COMMIT` is shared by worker and hub, bumping `NATIVELINK_COMMIT` in mono for a worker-only fix still triggers a `main` release build that advances `release-latest-built.json`, which trips `nl-hub-version-drift` after 24 hours if the hub is not rolled out (and after 6 hours once the worker rollout is approved, since worker approval also updates `release-latest-approved.json` at `controller.py:560`). The repo owner can either approve the hub rollout during a quiet window or, if worker-only bumps become frequent, scope `release-latest-approved.json` updates in `controller.py` to hub approvals — left unchanged for v1 to honour the zero-deployment-change constraint.

---

## Proposed implementation task breakdown

Breakdown size: 5 entries (4 in-scope, 1 deferred) — The migration crosses two repositories and three hard review/rollout boundaries: (1) an offline mono port-and-equivalence generator for the 15-patch stack, (2) a spinyfin/nativelink PR standing up fork Buildkite CI, cube setup, and the standalone hub test fixture, (3) an atomic mono cutover PR repointing build-worker.sh, version identity, tests, runbooks, and the cross-host canary, and (4) a post-cutover mono retirement PR deleting patches/ and @nativelink_hub_source within the 25-file PR cap, plus (5) one deferred follow-on consolidating Linux's dual worker/hub build checkouts once the unified fork binary is deployed.

### Add offline patch-to-fork port tool and tree-equivalence test in mono

In spinyfin/mono (product: boss), build a deterministic migration script and offline Bazel verification test that converts tools/remote-execution/nativelink/patches/ into an ordered git commit series on top of upstream v1.8.6 (37f3b206a8e6d55613abae2b18a0665fff24e096), embeds each patch header and companion .md rationale into commit messages plus SPINYFIN_PATCHES.md, and proves byte-for-byte git tree equivalence before the repo owner pushes the seeded v1.8.6-spinyfin branch to spinyfin/nativelink. Requires mono#4932 (gRPC capability re-probing) to be merged first or included in the ported stack so unified worker binaries recover from transient hub-startup unavailability.

Task kind: project_task

Major deliverables:

1. Implement tools/remote-execution/nativelink/port_patches_to_fork.py to apply build-worker.sh's ordered patch stack onto NativeLink v1.8.6 (37f3b206a8e6d55613abae2b18a0665fff24e096) as one commit per patch with synthesized rationale commit messages and a generated SPINYFIN_PATCHES.md inventory.
2. Enforce three automated git tree-hash proofs in the tool: commit-4 matches the Darwin worker patch tree, the stack tip matches sequential git apply of all patches on v1.8.6 byte-for-byte, and the diff against the Linux hub patch tree touches only the worker-patch files.
3. Add a hermetic Bazel py_test exercising the port and all three tree-equivalence assertions offline against @nativelink_hub_source//file.

Likely changed files:

- `tools/remote-execution/nativelink/port_patches_to_fork.py`
- `tools/remote-execution/tests/port_patches_to_fork_test.py`
- `tools/remote-execution/BUILD.bazel`

Estimated size: ~3 files / ~500 changed lines

Reasoning: Mechanically generating and verifying the linear commit stack from mono's checked-in patches against the pinned 1.8.6 archive avoids error-prone manual patch porting and prevents GitHub squash-merges from collapsing per-patch git blame history when seeding v1.8.6-spinyfin.

Scope: in-scope

Effort: medium

Dependencies: none

### Add Buildkite CI, cube workspace setup, and standalone hub fixture in spinyfin/nativelink

A PR in spinyfin/nativelink against v1.8.6-spinyfin (dispatched under the nativelink product, not mono's boss product). Stands up fork Buildkite verification on Linux (bazel-any) and macOS (macos-arm64) covering every integration suite mono's release currently gates on, checks in the standalone size-partitioned zstd hub store fixture for hub_compressed_bytestream_round_trip alongside SPINYFIN_PATCHES.md, and configures cube workspace lifecycle and agent instructions.

Task kind: project_task

Major deliverables:

1. Add .buildkite/pipeline.yml and .buildkite/steps/ci.sh in spinyfin/nativelink to build //:nativelink with rustfmt and clippy aspects and run Linux and macOS unit/integration suites (including bytestream_server_test_test, zstd_store_test_test, size_partitioning_store_test_test, and store_trait_test_test) on every fork PR.
2. Commit nativelink-service/tests/data/mono-hub.json5 (seeded from mono's size-partitioned zstd hub topology) and SPINYFIN_PATCHES.md so standalone fork builds compile and pass bytestream_server_test_test without a mono checkout.
3. Add .cube/setup.yaml, .cube/cleanup-bazel-output-base.sh, and AGENTS.md so cube-leased fork workspaces run cleanly under agents and reclaim free Bazel output bases under disk pressure.

Likely changed files:

- `.buildkite/pipeline.yml`
- `.buildkite/steps/ci.sh`
- `.cube/setup.yaml`
- `.cube/cleanup-bazel-output-base.sh`
- `AGENTS.md`
- `SPINYFIN_PATCHES.md`
- `nativelink-service/tests/data/mono-hub.json5`

Estimated size: ~7 files / ~550 changed lines

Reasoning: Targets spinyfin/nativelink (filed under the separate nativelink product after manual repo, Buildkite, cube, and v1.8.6-spinyfin seed setup) and proves fork PR CI green on both Linux and macOS before mono repoints its build recipe.

Scope: in-scope

Effort: medium

Dependencies: Add offline patch-to-fork port tool and tree-equivalence test in mono

### Switch mono NativeLink build, version identity, tests, and runbooks to pinned fork commit

In spinyfin/mono (product: boss), freeze tools/remote-execution/nativelink/patches/ against new patch PRs (porting any open straggler such as mono#5021 directly to spinyfin/nativelink first), switch build-worker.sh from TraceMachina/nativelink + patches/ to the merged spinyfin/nativelink commit SHA, adopt the 1.8.6+spinyfin.<12-char-sha> binary version string (keeping manual hub.json5 sync compatible with both zstd-at-rest.size-partitioning and +spinyfin. during transition), retire @nativelink_rustfmt now that fork CI runs rustfmt_aspect, update tests and runbooks, and run the mandatory cross-host side-by-side canary exercising both candidate hub and candidate worker binaries.

Task kind: project_task

Major deliverables:

1. Repoint tools/remote-execution/nativelink/build-worker.sh to spinyfin/nativelink at the pinned v1.8.6-spinyfin commit SHA, remove the PATCHES array and patch-apply loop, stamp nativelink --version as <upstream>+spinyfin.<12-char-sha>, and overwrite nativelink-service/tests/data/mono-hub.json5 with mono's live hub.json5 during hub build/verify.
2. Update .buildkite/steps/nativelink-release.sh recipe hashing, tools/remote-execution/tests/config_test.sh, hub_compression_test.py, hub_metrics_exporter_test.sh, and @nativelink_rustfmt wiring, plus all four operational runbooks for the fork commit version format and two-repo canary workflow.
3. Execute and record the cross-host side-by-side canary on headcrash running both the fork-built candidate hub binary and a fork-built candidate off-host worker binary against a real compressed mono Bazel build with zero ByteStream errors before review.

Likely changed files:

- `tools/remote-execution/nativelink/build-worker.sh`
- `tools/remote-execution/nativelink/rustfmt_repository.bzl` (delete)
- `.buildkite/steps/nativelink-release.sh`
- `.buildkite/pipeline-nativelink-release.yml`
- `.buildkite/steps/tests/nativelink_pipeline_test.py`
- `tools/remote-execution/tests/config_test.sh`
- `tools/remote-execution/tests/hub_compression_test.py`
- `tools/remote-execution/tests/hub_compression_test.sh`
- `tools/remote-execution/tests/hub_metrics_exporter_test.sh`
- `tools/remote-execution/README.md`
- `tools/remote-execution/nativelink/release/README.md`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`
- `.buildkite/linux-agents-runbook.md`
- `tools/remote-execution/BUILD.bazel`
- `MODULE.bazel`

Estimated size: ~15 files / ~650 changed lines

Reasoning: build-worker.sh, nativelink-release.sh, config_test.sh, hub_compression_test.py, and the runbooks mutually assert version strings and recipe invariants, so cutting them over together in one 15-file mono PR keeps every test green atomically while leaving patches/ deletion for a separate post-cutover cleanup PR below the 25-file cap.

Scope: in-scope

Effort: large

Dependencies: Add Buildkite CI, cube workspace setup, and standalone hub fixture in spinyfin/nativelink

### Delete tools/remote-execution/nativelink/patches/, migration helper, and @nativelink_hub_source

In spinyfin/mono (product: boss), after the fork cutover PR merges and the first fork-built main release build succeeds (or rolls out through the existing Buildkite worker/hub approval gates), remove the retired tools/remote-execution/nativelink/patches/ directory (~19 files, ~12,720 whole-file deleted lines; 0 non-deleted files toward change/file-count), delete the temporary migration script and @nativelink_hub_source archive rule, and enforce absence of nativelink/patches/ in config_test.sh (~120 edited lines across the 3 surviving files).

Task kind: project_task

Major deliverables:

1. Delete all patch and rationale files under tools/remote-execution/nativelink/patches/ along with the one-time port_patches_to_fork.py helper and its test.
2. Remove the @nativelink_hub_source http_file archive from MODULE.bazel and tools/remote-execution/BUILD.bazel.
3. Add a regression check in tools/remote-execution/tests/config_test.sh asserting that tools/remote-execution/nativelink/patches/ and `*.patch` files remain absent.

Likely changed files:

- `tools/remote-execution/nativelink/patches/*.patch` (~15 deleted files)
- `tools/remote-execution/nativelink/patches/*.md` (~4 deleted files)
- `tools/remote-execution/nativelink/port_patches_to_fork.py` (delete)
- `tools/remote-execution/tests/port_patches_to_fork_test.py` (delete)
- `MODULE.bazel`
- `tools/remote-execution/BUILD.bazel`
- `tools/remote-execution/tests/config_test.sh`

Estimated size: ~24 files / ~120 changed lines

Reasoning: Separating retirement from the cutover PR keeps both PRs under the 25-file planner bound and gates deletion of the mono patch archive on the first fork-built release artifacts building and validating cleanly on main (while host rollbacks continue relying on saved on-host snapshots and retained Buildkite artifacts, not patches/).

Scope: in-scope

Effort: small

Dependencies: Switch mono NativeLink build, version identity, tests, and runbooks to pinned fork commit

### Consolidate Linux worker and hub release builds onto a single fork checkout

After the unified fork binary has rolled out to both Linux workers and headcrash's hub, stop maintaining separate $source_dir and ${source_dir}-hub Bazel trees on Linux CI agents so Linux NativeLink verification and release builds compile //:nativelink once instead of twice while keeping linux-x86_64.tar.gz's file layout unchanged.

Task kind: project_task

Major deliverables:

1. Collapse .buildkite/steps/nativelink-release.sh and build-worker.sh on Linux from two separate Bazel checkouts ($source_dir and ${source_dir}-hub) into one shared fork checkout that compiles //:nativelink once and runs the union of Linux worker and hub test targets.
2. Stage the single compiled Linux nativelink binary into both binaries/nativelink and binaries/hub/nativelink so bundle.py, controller.py, and hub_install.py keep their existing archive layout and rollback contracts unchanged.

Likely changed files:

- `tools/remote-execution/nativelink/build-worker.sh`
- `.buildkite/steps/nativelink-release.sh`
- `.buildkite/steps/nativelink_verify_source.py`
- `.buildkite/steps/tests/nativelink_pipeline_test.py`
- `tools/remote-execution/tests/hub_compression_test.py`

Estimated size: ~5 files / ~180 changed lines

Reasoning: Once both roles build from the same unified fork commit with the same 1.8.6+spinyfin.<sha> version string, compiling two Linux source trees is duplicate work, but keeping the two-invocation structure during initial cutover isolates source-provenance migration from CI cache-path consolidation.

Scope: deferred (future / not a v1 blocker)

Effort: small

Dependencies: Delete tools/remote-execution/nativelink/patches/, migration helper, and @nativelink_hub_source
