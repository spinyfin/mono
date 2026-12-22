# NativeLink test-only routing for Azure Spot Linux workers

- **Date:** 2026-12-22
- **Kind:** investigation (markdown writeup only; no production code or policy changes; follow-up implementation items are listed in section 8)
- **Pinned versions audited:** `mono` `main` at `eea70cae`, Bazel `9.3.3` (`.bazelversion`), NativeLink `1.8.6` pinned at `37f3b206a8e6d55613abae2b18a0665fff24e096` (`tools/remote-execution/nativelink/release/config.py:13-15`, `tools/remote-execution/nativelink/build-worker.sh:21-22`)
- **Related docs:** [`tools/remote-execution/README.md`](../../../remote-execution/README.md), [`tools/remote-execution/nativelink/release/README.md`](../../../remote-execution/nativelink/release/README.md), [`tools/test-sandbox/README.md`](../../../test-sandbox/README.md), [`.buildkite/linux-agents-runbook.md`](../../../../.buildkite/linux-agents-runbook.md)

This investigation determines whether the pinned Bazel `9.3.3` and NativeLink `1.8.6` remote-execution stack can safely offload Linux test actions (`TestRunner`) to ephemeral Azure Spot workers (`Standard_D16ads_v5`, piloting one and then two VMs) while keeping the five on-premise Linux workers eligible for all actions. It combines static verification of the pinned Bazel and NativeLink sources with isolated `bazel aquery` traces, existing Bazel configuration tests, and a faithful scheduler routing model against the 13-worker `hosts.json` inventory.

## TL;DR

- **A worker label alone never excludes non-tests.** NativeLink's `WorkerCapabilityIndex::find_matching_workers` and `PlatformProperties::is_satisfied_by` check only the properties present on the **action** against each worker (`worker_capability_index.rs:133-226`, `platform_properties.rs:47-78`). An extra label on a Spot worker is ignored by untagged `Rustc`, `Clippy`, and `Genrule` actions, and multi-valued worker capability lists overwrite earlier values with the last entry on registration (`worker_api_server.rs:228-237`). Fail-closed non-test exclusion requires every non-test action to carry `local_only = Exact("1")` — advertised by all 13 static local workers and **omitted** by Spot workers — with `local_only` stripped on the hub exclusively for Linux test actions.
- **Unpatched Bazel `9.3.3` + NativeLink `1.8.6` can enforce strict test-only eligibility and retry on worker loss, but has two scheduler/client routing gaps and four operational blockers.**
  1. **Local-first spillover gap in NativeLink `1.8.6`:** `LeastRecentlyUsed` (the hub's active default) and `LeastLoaded` ignore `PropertyType::Priority` completely (`api_worker_scheduler.rs:1626-1645`), sending 16.7 %–28.6 % of Linux tests to 1–2 Spot VMs even when all 65 local Linux slots are idle. Switching `MAIN_SCHEDULER` to `BestFit` (`api_worker_scheduler.rs:1647-1660`) enforces strict local-before-Spot spillover at slot 66, **but** its `fit_leftover_permille` secondary sort key (`api_worker_scheduler.rs:296-319`) bin-packs the shared macOS and Linux pools onto the smallest hosts first — saturating 10-slot 16 GB Mac minis (`arbitrary`, `determinist`, `rascal`) to 10/10 concurrent Rust compiles while 28-slot `gravitas` and `killingtime` sit idle, and saturating `diziet` (2), `zoologist` (3), and `headcrash` (16, the hub host) before `ethicsgradient` (24).
  2. **Bazel CLI property drop under custom execution platforms:** Defining `exec_properties = {"OSFamily": "linux", "test.spot_eligible": "1"}` on a Linux execution `platform(...)` cleanly tags only `TestRunner` spawns via Bazel's built-in `"test"` exec group (`TestActionBuilder.java:19, 154`), **but** `PlatformUtils.getPlatformProto` (`PlatformUtils.java:119-125`) silently discards `--remote_default_exec_properties` whenever the execution platform has non-empty `exec_properties`. That breaks the documented per-worker sandbox verification command (`--remote_default_exec_properties=worker-host=<name>` in `tools/test-sandbox/README.md:390`) unless `--extra_execution_platforms=` is also cleared, and causes a one-time Linux test Action Cache key invalidation.
  3. **Graceful Spot shutdown `(Exit 9)` trap:** Under systemd's default `KillMode=control-group` and NativeLink's default `drain_on_shutdown: false` (`cas_server.rs:1557`), stopping a worker on Spot eviction sends `SIGTERM` to child `bwrap`/test processes while `nativelink` is still connected; `RunningActionsManagerImpl` maps signal death to `EXIT_CODE_FOR_SIGNAL = 9` (`running_actions_manager.rs:104`) and reports a **failed test (`exit_code: 9`)** instead of triggering `max_worker_loss_retries`.
  4. **Static-fleet assumptions in release/health/CI tooling:** `release/controller.py:259-269` (`fleet_ready` exact worker-set equality), `hub-health.sh:214-216, 275-277` + `nativelink-hub.yaml:174-230` (`expected_workers: 13` and `max_forced_evictions: 2`), and `.buildkite/steps/linux-sandbox-drift.py` (`CI_LINUX_SANDBOX_STATUS_URLS` fail-closed preflight) will block deployments, mask dead office workers, or fail CI closed whenever an ephemeral Spot VM connects or is preempted.
- **Recommended smallest viable design:** Keep **zero Bazel config or cache-key changes** (`0 %` compile and `0 %` test AC invalidation; `--remote_default_exec_properties=worker-host=<name>` keeps working unchanged) by adding a **~25-line hub patch** alongside the two existing patches in `tools/remote-execution/nativelink/patches/`:
  1. Make `WorkerAllocationStrategy::LeastRecentlyUsed` rank by `priority_matches` first while preserving exact LRU round-robin within each priority tier (~6 lines in `api_worker_scheduler.rs:1626-1630`).
  2. Read Bazel's already-transmitted REAPI `RequestMetadata.action_mnemonic` (`BAZEL_METADATA_KEY` in `origin_event.rs:31-44`) in `ExecutionServer::build_action_info` (`execution_server.rs:311-328`) to synthesize an ephemeral `spot_eligible = "1"` routing property only when `OSFamily == "linux"`, `action_mnemonic == "TestRunner"`, and `worker-host` is absent (~18 lines), paired with `local_only: "exact"` and `worker_tier: "priority"` in `hub.json5` `property_modifier`.
  3. Configure Spot `Standard_D16ads_v5` workers (16 slots, NVMe CAS + `work` dir on the 600 GiB local ephemeral disk) with `drain_on_shutdown: true`, `KillMode=process`, `TimeoutStopSec=25s`, an Azure IMDS `Preempt` poller, HTTP/2 keepalives (`10 s / 20 s`), `ExecStartPre` fail-closed sandbox sync, and `worker_tier != "spot"` filtering in `controller.py`, `hub-health.sh`, and `worker-slots-exporter.py`.

---

## 1. Motivation, baseline fleet, and WAN boundary

### 1.1 Action and egress asymmetry

Between midnight and 13:03 CET on 2026-12-22, the NativeLink hub handled **55,833 remote actions**, of which **23,804 (42.6 %) were `TestRunner` actions**. Offloading mixed compile/link and test traffic across a residential/office WAN link is dominated by large binary and `.rlib`/`.rmeta` artifacts written back to the hub's Content-Addressable Store (`SHARED_CAS`), whereas test execution writes back only small result metadata (`test.log`, `test.xml`, `test.cache_status`):

| Offload scenario (2026-12-22 through 13:03 CET) |              Remote actions | Gross recorded output returned to hub | Relative output volume |
| ----------------------------------------------- | --------------------------: | ------------------------------------: | ---------------------: |
| Observed baseline on `headcrash`                | 55,833 total (23,804 tests) |                    local LAN/loopback |                      — |
| Simulated 30 % **mixed** action offload         |       ~16,750 mixed actions |                         **319.56 GB** |               1,238.6× |
| Simulated 30 % **test-only** offload            |         ~7,141 test actions |                          **0.258 GB** |               **1.0×** |

_(Figures exclude unrecorded gRPC/frame overhead and unrecorded logs.)_

Restricting Azure Spot workers strictly to Linux `TestRunner` actions eliminates the 319.56 GB output return cliff, but **input transfer in the reverse direction (`headcrash` → Spot worker)** remains a first-order design constraint:

- Every cache-miss `TestRunner` executing on Azure Spot must fetch its stripped test executable (`--config=ci-strip` passes `-Cstrip=symbols` in `.ci.bazelrc:64-67`), dynamic libraries, and runfiles from `headcrash:50051` (`SHARED_CAS`, zstd-compressed).
- That download traffic is **upload egress from the office uplink** hosting `headcrash`.
- Therefore, **strict local-first spillover** is required not only for latency and Spot preemption isolation, but also to avoid paying office upload bandwidth whenever the 65 local Linux slots can absorb the load, and Spot workers must place a large persistent `WORKER_FAST_SLOW_STORE` (150 GB cap) on local ephemeral NVMe so shared toolchains, test wrappers, and unchanged test inputs are fetched once per VM lifetime.

### 1.2 Current hub, static worker inventory, and Linux CI flags

The hub runs on `headcrash` (`Ubuntu 24.04`, x86_64) as a single `nativelink` process exposing unauthenticated gRPC on `0.0.0.0:50051` (`cas`, `ac`, `execution`, `bytestream`, `capabilities`), worker API on `0.0.0.0:50061`, and loopback admin/metrics on `127.0.0.1:50071` (`tools/remote-execution/nativelink/hub.json5:270-360`, `release/hub.json:1-27`). `MAIN_SCHEDULER` is a single `property_modifier` scheduler wrapping one `simple` scheduler shared by both macOS and Linux (`hub.json5:181-289`).

Per `tools/remote-execution/nativelink/release/hosts.json:1-160` and `release/hub.json:11` (`expected_workers: 13`), the static fleet has **13 workers (187 total slots)**:

- **8 macOS arm64 workers (122 slots):** `anaplian` (12), `skaffen` (12), `arbitrary` (10), `determinist` (10), `rascal` (10), `zakalwe` (12), `gravitas` (28), `killingtime` (28), advertising `OSFamily: "darwin"`, `cpu_count` (`minimum`), and `worker-host`.
- **5 local Linux x86_64 workers (65 slots):** `empiricist` (20), `zoologist` (3), `diziet` (2), `ethicsgradient` (24), and `headcrash` (16), all Ubuntu 26.04 (`resolute`) except `headcrash` on Ubuntu 24.04 (`tools/remote-execution/README.md:54-60`; note `release/README.md:196` prose still says "four Linux workers", predating `ethicsgradient`), advertising `OSFamily: "linux"`, `cpu_count` (`minimum`), and `worker-host`.
- **Proposed Azure Spot pilot pool (+16, then +32 Linux test-only slots):** 1 then 2 `Standard_D16ads_v5` VMs (16 vCPUs AMD EPYC, 64 GiB RAM, 600 GiB local ephemeral NVMe temp disk), sizing `cpu_count = 16` slots per VM (`4 GiB` RAM/slot).

Linux CI steps select `--config=ci-linux --config=ci-remote-linux` via `.buildkite/steps/ci-env.sh` and `.buildkite/steps/remote-execution.sh:81-118`, which expands in `.ci.bazelrc:156-176` and `.bazelrc:141-151` to:

- `--jobs=64`, `--noremote_local_fallback`, `--remote_timeout=3600`, `--remote_cache_compression`, `--remote_download_outputs=minimal`
- `--remote_default_exec_properties=OSFamily=linux`
- `test:ci-remote-linux --config=remote-tests` (`--strategy=TestRunner=remote`, `--test_env=MONO_TEST_REMOTE_EXECUTION=1`), plus `--flaky_test_attempts=2` from `.bazelrc:78`.

Every Linux worker runs all actions through `entrypoint: "/home/bduff/nativelink/action-sandbox.sh"` (`tools/test-sandbox/linux_remote_action_sandbox.sh:1-100`), wrapping commands in `bwrap --die-with-parent --unshare-pid --unshare-ipc --unshare-uts --unshare-cgroup-try`, `--unshare-net` (unless `MONO_TEST_ALLOW_NETWORK=1` from `network_enabled_rust_test` in `tools/test-sandbox/defs.bzl:18-40`), read-only `/` with isolated `/home`, `/run`, and `--tmpfs /tmp` when `TEST_TMPDIR` is set.

---

## 2. Bazel `9.3.3` action graph and effective execution properties

### 2.1 Full Linux CI action census (`bazel aquery`)

Running `bazel aquery --include_artifacts=false --include_commandline=false --output=jsonproto` across the full non-macOS PR verification target set with Clippy enabled (`--aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks -- //... -//tools/boss/app-macos/... -//tools/boss/installer/... -//lib/swift/... -//tools/capture-service/macos/...`) produces **6,163 actions across 757 configured targets**:

| Mnemonic                                  |   Count | Remotely executed? | What it includes                                                                                                                                                                                                | Exec group / platform today              |
| ----------------------------------------- | ------: | :----------------: | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------- |
| `Rustc`                                   |   1,055 |        Yes         | Library `.rlib`, `rust_binary`, **`rust_test` compilation & linking**, proc-macros, Cargo `build.rs` compilation & execution                                                                                    | default (`""`), `@@platforms//host:host` |
| `RustcMetadata`                           |     639 |        Yes         | Pipelined `.rmeta` compilation (`pipelined_compilation=true`)                                                                                                                                                   | default (`""`), `@@platforms//host:host` |
| `Clippy`                                  |     574 |        Yes         | `rust_clippy_aspect` lint checks on library, binary, **and test** targets                                                                                                                                       | default (`""`), `@@platforms//host:host` |
| **`TestRunner`**                          | **506** |      **Yes**       | **Actual test execution (`rust_test`, `rust_doc_test`, `sh_test`, `py_test`)**                                                                                                                                  | **`"test"`, `@@platforms//host:host`**   |
| `CcStrip`                                 |      53 |        Yes         | Debug-symbol stripping (`CopyOptExecutable` / stripped binaries)                                                                                                                                                | default (`""`), `@@platforms//host:host` |
| `Genrule`                                 |      44 |        Yes         | Shell genrules (`build-worker`, `repobin`, packaging)                                                                                                                                                           | default (`""`), `@@platforms//host:host` |
| `PyCompile` / `PythonZipper`              |      27 |        Yes         | Python bytecode & zip packaging                                                                                                                                                                                 | default (`""`), `@@platforms//host:host` |
| `WasmComponent` / `PrecompileCwasm`       |       7 |        Yes         | Wasm component packaging & AOT precompile (`kiro-driver-artifacts`)                                                                                                                                             | default (`""`), `@@platforms//host:host` |
| `GenProtoDescriptorSet` / `ProstGenProto` |      10 |        Yes         | Protobuf codegen (`prost` / `protoc`)                                                                                                                                                                           | default (`""`), `@@platforms//host:host` |
| `CppModuleMap` / `CppCompile` / `CppLink` |       6 |        Yes         | C/C++ compilation & linking                                                                                                                                                                                     | default (`""`), `@@platforms//host:host` |
| `Action` / `CopyOptExecutable`            |       4 |        Yes         | Custom Starlark `ctx.actions.run` actions                                                                                                                                                                       | default (`""`), `@@platforms//host:host` |
| `RustdocTest`                             |       1 |        Yes         | Generates launcher script for `feature-flags_doc_test` (actual doctest run is `TestRunner`)                                                                                                                     | default (`""`), `@@platforms//host:host` |
| Internal Bazel non-spawn actions          |   3,237 |    No (in-proc)    | `Symlink` (741), `RepoMappingManifest` (494), `SourceSymlinkManifest` (484), `SymlinkTree` (484), `RunfilesTree` (484), `TemplateExpand` (339), `FileWrite` (117), `ExecutableSymlink` (92), `SolibSymlink` (2) | local Skyframe                           |

Three action-level details verified in this graph matter directly for test-only routing:

1. **Zero targets or platforms set `exec_properties` today.** Across all 6,163 actions, `platformProperties` is `[]` and `executionPlatform` is `@@platforms//host:host`. All five custom platforms in `platforms/BUILD.bazel:1-46` (`macos_arm64`, `macos_x86_64`, `linux_x86_64`, `linux_x86_64_musl`, `wasm32_wasip2`) are target-transition platforms (`--platforms=//platforms:...` via Starlark transitions) with no `exec_properties`; cross-compiled targets (`wasm32_wasip2`, `linux_x86_64_musl`) still execute their `Rustc` and `WasmComponent` actions on the Linux x86_64 execution platform.
2. **Target `tags` cannot separate test execution from test compilation.** Inspecting `network_enabled_rust_test` targets (`tags = ["requires-network"]` in `tools/test-sandbox/defs.bzl:18-40`) with `bazel aquery` confirms that Bazel propagates target tags into `executionInfo` on **both** the `Rustc` action compiling the test binary (`execInfo=[('requires-network', '')]`) and the `TestRunner` action executing it. All `no-remote-exec` / `local` tests in the repo are also tagged `manual` and excluded from wildcards.
3. **Every spawn of a test run shares mnemonic `"TestRunner"` and exec group `"test"`.** In Bazel `9.3.3`, `TestActionBuilder.java:19, 152-168` binds every `TestRunnerAction` to `DEFAULT_TEST_RUNNER_EXEC_GROUP = "test"` (unless `--experimental_use_target_platform_for_tests` is enabled, which defaults to `false` at `CoreOptions.java:1114-1122`). `StandaloneTestStrategy.java:132, 470, 512` creates up to three `SimpleSpawn` instances for one test attempt — the primary `test-setup.sh` test execution, the fallback `test-xml-generator.sh` XML Packaging spawn (when the test binary did not write `XML_OUTPUT_FILE`), and split coverage post-processing — all owned by `TestRunnerAction`, all carrying mnemonic `"TestRunner"`, and all inheriting `TestRunnerAction.getExecutionPlatform()` and its `"test"` exec-group `exec_properties`.

### 2.2 How Bazel `9.3.3` populates REAPI `Action.platform` and `Command.platform`

In `RemoteExecutionService.java:539-566` and `PlatformUtils.java:102-177`, Bazel builds the `build.bazel.remote.execution.v2.Platform` proto attached to both `Command` and `Action`:

1. **`--modify_execution_info` does NOT reach REAPI `Platform` properties.** `PlatformUtils.getPlatformProto` reads only `spawn.getCombinedExecProperties()`, `spawn.getExecutionPlatform().execProperties()`, and `remoteOptions.getRemoteDefaultExecProperties()`. It **never** reads `spawn.getExecutionInfo()`.
   - _Isolated `bazel aquery` verification on `//tools/remote-execution:config_test`:_ Passing `--modify_execution_info=TestRunner=+exec-pool=linux-test` mutates `TestRunner` `executionInfo` to `[('exec-pool=linux-test', '')]` and alters Bazel's local Skyframe `ActionKey` (`82d7609d...` → `6d9c0b6b...`), while leaving `platformProperties` completely empty (`[]`). NativeLink never sees `executionInfo`.
2. **`--remote_default_exec_properties` cannot target tests alone.** `RemoteOptions.java:601-610` defines a single global key-value list applied to all spawns without mnemonic or exec-group filtering.
3. **A custom execution `platform(...)` with `"test.<key>"` DOES isolate `TestRunner`, subject to two code-path traps in `PlatformUtils.java:116-156`:**
   - `ExecGroupCollection.parseExecProperties` (`ExecGroupCollection.java:201-215`) parses unprefixed keys (such as `"OSFamily": "linux"`) into the default exec group `""` (inherited by all exec groups unless overridden) and `"test.<key>"` into the `"test"` exec group (`RuleContext.java:1174-1197`).
   - **Trap A — `"OSFamily": "linux"` must also live on the `platform(...)`:** If a platform defined _only_ `exec_properties = {"test.spot_eligible": "1"}` and relied on `--remote_default_exec_properties=OSFamily=linux`, default-group spawns (`Rustc`, `Clippy`, `Genrule`) would have an empty `spawn.getCombinedExecProperties()`, fall into the `else if (spawn.getExecutionPlatform() != null)` branch at `PlatformUtils.java:126, 150`, copy the raw unparsed map `{"test.spot_eligible": "1"}` onto `Rustc`, and drop `OSFamily=linux` (`PlatformUtils.java:154-156` checks `if (properties.isEmpty())`). Including **both** `"OSFamily": "linux"` and `"test.spot_eligible": "1"` on the platform gives default-group spawns `{"OSFamily": "linux"}` and `"test"`-group spawns `{"OSFamily": "linux", "spot_eligible": "1"}`.
   - **Trap B — CLI `--remote_default_exec_properties` is silently ignored:** At `PlatformUtils.java:119-125`:
     ```java
     if (spawn.getExecutionPlatform() == null
         || spawn.getExecutionPlatform().execProperties().isEmpty()) {
       properties.putAll(defaultExecProperties);
       properties.putAll(spawn.getCombinedExecProperties());
     } else {
       properties = spawn.getCombinedExecProperties();
     }
     ```
     Whenever the active execution platform defines any `exec_properties`, `--remote_default_exec_properties` is **discarded**. Specifically, the repository's documented per-worker behavioral security gate (`bazel test --config=ci-linux --config=ci-remote-linux --nocache_test_results --remote_default_exec_properties=OSFamily=linux --remote_default_exec_properties=worker-host=<name> //tools/test-sandbox/...` in `tools/test-sandbox/README.md:386-393` and `.buildkite/linux-agents-runbook.md:242-249`) would **silently drop `worker-host=<name>`** and pass on any available Linux worker instead of testing `<name>`.
4. **REAPI `RequestMetadata.action_mnemonic` is already transmitted on every gRPC `Execute` call.** `TracingMetadataUtils.buildMetadata` (`TracingMetadataUtils.java:85`) attaches `action_mnemonic` (`"TestRunner"`, `"Rustc"`, `"Clippy"`, etc.) in the `build.bazel.remote.execution.v2.requestmetadata-bin` gRPC header on every remote request. NativeLink `1.8.6` already parses this header into request context (`BAZEL_METADATA_KEY` in `nativelink-util/src/origin_event.rs:31-44`), and mono's existing `patches/workload-metrics.patch` already consumes `RequestMetadata` on `headcrash` (`tools/remote-execution/nativelink/workload-metrics.md`), though unpatched `ExecutionServer::build_action_info` (`execution_server.rs:286-354`) does not yet project `action_mnemonic` into `ActionInfo.platform_properties`.

---

## 3. NativeLink `1.8.6` routing, preference, and worker-loss analysis

### 3.1 Strict cloud test eligibility and non-test exclusion proof

**Why a worker label alone fails (`PROVEN`):**

In `nativelink-scheduler/src/worker_capability_index.rs:133-226` and `nativelink-util/src/platform_properties.rs:47-78`, worker matching iterates **exclusively over `action_properties.properties`**:

```rust
// nativelink-util/src/platform_properties.rs:47-55
pub fn is_satisfied_by(&self, worker_props: &Self) -> bool {
    for (prop, action_value) in &self.properties {
        if !Self::property_satisfied(prop, action_value, worker_props) {
            return false;
        }
    }
    true
}
```

Any extra property advertised only by a Spot worker (for example `role: "test-only"` or `pool: "spot"`) is never inspected unless the **action** also requests that property. Conversely, if tests requested `action_kind: "test"` and non-tests requested `action_kind: "build"`, a local Linux worker cannot advertise `action_kind: { values: ["build", "test"] }`: `make_connect_worker_request` (`nativelink-worker/src/worker_utils.rs:29-49`) serializes two `Property` records with the same key, and `WorkerApiServer::inner_connect_worker` (`nativelink-service/src/worker_api_server.rs:228-237`) inserts them sequentially into `HashMap<String, PlatformPropertyValue>`, **overwriting** `"build"` with `"test"`.

**Why `PropertyType::exact` (and NOT an unlisted `Unknown` property) is required for fail-closed exclusion (`PROVEN`):**

If `hub.json5` omitted a property from `supported_platform_properties`, `PlatformPropertyManager::make_prop_value` would classify it as `PlatformPropertyValue::Unknown`. At `platform_properties.rs:71-74` and `worker_capability_index.rs:163-170`, `Unknown` **exempts any worker that does not advertise the key at all**:

```rust
// nativelink-util/src/platform_properties.rs:71-74
// Missing key on worker is allowed for dynamic properties (e.g., worker-host)
// unless the worker explicitly defines a conflicting value.
PlatformPropertyValue::Unknown(v) => worker_val.is_none_or(|wv| { ... }),
```

If an exclusion flag were `Unknown`, a Spot worker that omitted the key would be **eligible** for every compile action! Declaring `local_only: "exact"` in `SimpleScheduler.supported_platform_properties` hits `PlatformPropertyValue::Exact` (`platform_properties.rs:59-64`, `worker_capability_index.rs:155-162`), which returns `false` unless `worker.properties.get("local_only") == Some(&Exact("1"))`.

**Fail-closed property matrix (`PROVEN`):**

- **Static macOS workers (8 hosts) & static local Linux workers (5 hosts):** advertise `local_only: { values: ["1"] }` and `worker_tier: { values: ["local"] }`.
- **Azure Spot Linux workers (1–2 hosts):** **omit `local_only`** (or set `local_only: { values: ["0"] }`; omitting fails closed under `Exact`) and advertise `worker_tier: { values: ["spot"] }`. (Note: Spot workers **must** advertise a `worker_tier` key — e.g. `"spot"` — because `WorkerCapabilityIndex::find_matching_workers` at `worker_capability_index.rs:195-218` intersects `property_presence.get(prop_name)` for `Priority` properties before scoring!)
- **Hub `property_modifier` (`property_modifier_scheduler.rs:95-139`):**
  1. `Add("local_only", "1")` and `Add("worker_tier", "local")` on every incoming action.
  2. `Replace { name: "spot_eligible", value: Some("1"), new_name: "local_only", new_value: Some("0") }`
  3. `Replace { name: "local_only", value: Some("0"), new_name: "spot_cleared", new_value: None }`
  4. `Remove("spot_cleared")` and `Remove("spot_eligible")`.

Because `PropertyModifierScheduler::inner_add_action` runs after `ActionResult` cache lookup and mutates only the in-memory `ActionInfo.platform_properties` passed to `SimpleScheduler`, **`local_only` and `worker_tier` never enter REAPI `Action` or `Command` digests**. And because `nativelink-deploy` updates static workers before the manually gated `nativelink-hub-deploy` step (`release/README.md:1-10`), static workers can advertise `local_only: "1"` and `worker_tier: "local"` while the running hub still treats them as unused `Unknown` properties — enabling a zero-downtime rollout.

**Isolated simulation proof across all action shapes (13 static + 2 Spot workers):**

| Incoming action shape                                                                  | Effective properties reaching `SimpleScheduler`                                                                  | Eligible workers (`WorkerCapabilityIndex` + `is_satisfied_by`) |   Spot workers eligible?   |
| -------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------- | :------------------------: |
| macOS compile or test (`OSFamily=darwin`)                                              | `OSFamily=Exact(darwin)`, `cpu_count=Min(4\|1)`, `local_only=Exact(1)`, `worker_tier=Priority(local)`            | 8 macOS local workers only                                     |        **No (0/2)**        |
| Linux `Rustc` / `Clippy` / `Genrule` / `CcStrip` (`OSFamily=linux`)                    | `OSFamily=Exact(linux)`, `cpu_count=Min(4\|1)`, `local_only=Exact(1)`, `worker_tier=Priority(local)`             | 5 local Linux workers only                                     |        **No (0/2)**        |
| Linux `Rustc` compiling a `rust_test` binary (`OSFamily=linux`)                        | `OSFamily=Exact(linux)`, `cpu_count=Min(4)`, `local_only=Exact(1)`, `worker_tier=Priority(local)`                | 5 local Linux workers only                                     |        **No (0/2)**        |
| Linux `TestRunner` pinned to `--remote_default_exec_properties=worker-host=empiricist` | `OSFamily=Exact(linux)`, `cpu_count=Min(1)`, `worker-host=Unknown(empiricist)`, _(with or without `local_only`)_ | `empiricist` only                                              |        **No (0/2)**        |
| Linux `TestRunner` pinned to `worker-host=az-spot-1` (explicit canary gate)            | `OSFamily=Exact(linux)`, `cpu_count=Min(1)`, `worker-host=Unknown(az-spot-1)`, `worker_tier=Priority(local)`     | `az-spot-1` only                                               | **Yes (`az-spot-1` only)** |
| Normal Linux `TestRunner` (`OSFamily=linux` + `spot_eligible=1`)                       | `OSFamily=Exact(linux)`, `cpu_count=Min(1)`, `worker_tier=Priority(local)` _(no `local_only`)_                   | 5 local Linux (`priority=1`) + 2 Spot (`priority=0`)           |  **Yes (spillover tier)**  |
| Malformed action missing `OSFamily`                                                    | `cpu_count=Min(4)`, `local_only=Exact(1)`, `worker_tier=Priority(local)`                                         | Static local workers only                                      |    **No (fail-closed)**    |

### 3.2 Local preference with spillover (`GAP` in unpatched NativeLink `1.8.6`)

Inspecting `ApiWorkerScheduler::match_worker_for_action` (`nativelink-scheduler/src/api_worker_scheduler.rs:1624-1660`) reveals a sharp divide across NativeLink's four `WorkerAllocationStrategy` variants:

| Strategy                                |        Honors `PropertyType::Priority`?        | Behavior with 5 local Linux workers (65 slots) + 2 Spot workers (32 slots)                                                                                                                                            | Verdict                            |
| --------------------------------------- | :--------------------------------------------: | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------- |
| `LeastRecentlyUsed` _(current default)_ | **No** (`schedulers.rs:58-63` `TODO(palfrey)`) | Round-robins across all 7 Linux workers immediately: **2/7 (28.6 %) of Linux tests dispatch to Spot while all 65 local slots are idle**, triggering unnecessary WAN test-binary downloads and Spot eviction exposure. | Fails local preference             |
| `MostRecentlyUsed`                      |                     **No**                     | Sticks to whichever single worker ran last, ignoring `Priority`.                                                                                                                                                      | Fails local preference             |
| `LeastLoaded`                           |                     **No**                     | Picks fewest `running_action_infos.len()`; an idle Spot worker (`0` running) beats `ethicsgradient` running 1 of 24 slots (`1` running).                                                                              | Fails local preference             |
| `BestFit`                               |   **Yes** (`usize::MAX - priority_matches`)    | Enforces strict local-first spillover (`0..64` on local Linux, `65+` on Spot), **but** applies `fit_leftover_permille` across the shared macOS + Linux `MAIN_SCHEDULER`.                                              | **Harmful intra-tier bin-packing** |

**Why unpatched `BestFit` is unsafe on `MAIN_SCHEDULER`:**

In `api_worker_scheduler.rs:1651-1658`, `BestFit` ranks matching workers by:

```rust
(
    usize::MAX - priority_matches(platform_properties, w),
    fit_leftover_permille(platform_properties, w),
    w.running_action_infos.len(),
)
```

where `fit_leftover_permille` (`api_worker_scheduler.rs:296-319`) computes `(available - needed) * 1000 / total`. For a 1-CPU test or a 4-CPU `Rustc` action on an idle pool, **`(total - needed) * 1000 / total` is smallest on the worker with the smallest `total` `cpu_count`**, and gets even smaller as that worker fills up! Replaying dispatches against the real `hosts.json` inventory in our isolated model shows:

- **macOS regression:** Ten concurrent 1-CPU or 4-CPU macOS actions pack a single 10-slot 16 GB Mac mini (`rascal` / `determinist` / `arbitrary`) to **10/10 slots** while 28-slot `gravitas` and `killingtime` sit at **0/28 slots**. `tools/remote-execution/README.md:49` specifically sets `default_cpu_count = 4` because 16 GB Macs can hold only ~3–4 concurrent heavy Rust compiles in RAM without swap thrashing; `BestFit` packs small Macs first and leaves the large studios idle until every 10–12 slot Mac is 100 % full.
- **Linux local regression:** Dispatches `0..64` fill `diziet` (2/2) → `zoologist` (3/3) → **`headcrash` (16/16, the hub host itself!)** → `empiricist` (20/20) before `ethicsgradient` (24 slots, the largest Linux worker) receives a single action at dispatch 42.
- **Spot spillover concentration:** Spillover dispatches `65..80` pack `az-spot-1` to 16/16 before `az-spot-2` receives 1 action, doubling the blast radius of a single VM preemption.

**The ~6-line hub fix (`Priority`-aware `LeastRecentlyUsed`):**

Replacing `.find(&worker_matches)` in `WorkerAllocationStrategy::LeastRecentlyUsed` (`api_worker_scheduler.rs:1626-1630`) with:

```rust
WorkerAllocationStrategy::LeastRecentlyUsed => workers_iter
    .rev()
    .filter(|(worker_id, _)| candidates.contains(worker_id))
    .filter(&worker_matches)
    .min_by_key(|(_, w)| usize::MAX - priority_matches(platform_properties, w))
    .map(|(_, w)| w.id.clone()),
```

preserves **exact LRU round-robin** inside every tier (because Rust's `Iterator::min_by_key` returns the **first** element achieving the minimum on ties, and `workers_iter.rev()` is ordered least-recently-used first) while strictly preferring `priority_matches == 1` (`worker_tier = "local"`) over `priority_matches == 0` (`worker_tier = "spot"`):

- macOS actions have identical `priority_matches == 1` across all 8 Macs → **100 % unchanged LRU round-robin**.
- Linux actions `0..64` round-robin evenly across `empiricist`, `zoologist`, `diziet`, `ethicsgradient`, and `headcrash` until all **65 local slots** are occupied (`0` actions on Spot).
- Linux `TestRunner` action `65` spills over to `az-spot-1`, action `66` to `az-spot-2`, alternating evenly across connected Spot VMs while Linux `Rustc`/`Clippy` actions wait only for local Linux slots.

### 3.3 Spot worker loss, retries, timeouts, and the `(Exit 9)` shutdown trap

#### Proven hub-side recovery mechanics (`PROVEN`)

1. **Immediate TCP stream disconnect (~0 s detection):** When a worker's gRPC `ConnectWorker` stream closes cleanly (TCP `FIN`/`RST`), `WorkerApiServer` (`worker_api_server.rs:408-415`) immediately invokes `scheduler.worker_disconnected(&worker_id)` → `immediate_evict_worker` (`api_worker_scheduler.rs:2541-2639`) → `UpdateOperationType::UpdateWithDisconnect` (`simple_scheduler_state_manager.rs:1518-1607`). Crucially, line 387 sets `had_going_away = !going_away_request.drain`: when a draining worker (`drain: true`) finally closes its stream with unfinished actions, `had_going_away` is `false`, so `worker_disconnected` **still runs immediately**.
2. **Silent VM preemption / blackhole (20–30 s detection):** If Azure yanks the VM without a TCP `FIN`/`RST`, the 1 s `remove_timedout_workers` sweep (`worker_api_server.rs:105-120`, `api_worker_scheduler.rs:3396-3465`) evicts the worker once silent past `worker_timeout_s = 30` (`hub.json5:209`), or requeues unacknowledged dispatches after `dispatch_ack_timeout_s = 20` (`hub.json5:221`), taking the same `UpdateWithDisconnect` path.
3. **Separate `worker_losses` retry budget:** `UpdateWithDisconnect` increments `worker_losses` (not `run_attempts`) against `max_worker_loss_retries = 6` (`hub.json5:247`, `simple_scheduler_state_manager.rs:1465-1480, 1525-1538`). Losing both Spot VMs back-to-back consumes at most 2 of 6 worker-loss retries and **0** of `max_job_retries = 3` or Bazel's `--flaky_test_attempts=2`, transparent to Bazel's open `Execute`/`WaitExecution` stream.
4. **Mid-upload death after `ExecuteComplete` is atomic and race-free:** At `local_worker.rs:716-762`, a worker sends `ExecuteComplete` to release its CPU capacity early while uploading outputs, then uploads blobs to `SHARED_CAS`, writes `SHARED_AC` (`cache_action_result` at line 756), and finally sends `ExecuteResult`. On the hub, `UpdateOperationType::ExecutionComplete` (`api_worker_scheduler.rs:2084-2090`) **keeps the operation in `worker.running_action_infos`** until `ExecuteResult` arrives. If the Spot VM dies mid-upload, `immediate_evict_worker` still finds the operation in `running_action_infos` and requeues it cleanly; `AC_MAIN_STORE`'s `completeness_checking` wrapper (`hub.json5:139-151`) further prevents any partial AC hit.
5. **All-Spot-evicted fallback & `reservation_hold` isolation:**
   - If **0 Spot workers** are connected, `unsatisfiable_action_timeout_s: 300` (`hub.json5:269`) **never** trips on Linux tests because all 5 local Linux workers satisfy `TestRunner`'s static property shape (`OSFamily=linux`, `cpu_count=1`).
   - A 4-CPU `Rustc` compile (`local_only=Exact("1")`) **never** places a `reservation_hold` on a 16-CPU Spot worker because `hold_worker_for` (`api_worker_scheduler.rs:1267-1269`) checks `platform_properties.is_satisfied_by(&worker.total_platform_properties)` first. And if any worker under hold disconnects, `immediate_evict_worker` clears its hold immediately (verified by `patches/hub-cpu-default-test.patch`).

#### Critical worker-side gaps (`GAP`) and fixes

1. **Systemd `KillMode=control-group` + `drain_on_shutdown: false` causes unretried `(Exit 9)` test failures (`GAP`):**
   - `headcrash-worker/nativelink-worker.service` uses systemd's default `KillMode=control-group`, and `worker.json5` leaves `drain_on_shutdown` at its default `false` (`nativelink-config/src/cas_server.rs:1557`).
   - When `systemctl stop nativelink-worker.service` runs (or Azure triggers a graceful OS shutdown), systemd sends `SIGTERM` to **every process in the cgroup simultaneously**, including child `bwrap` and test binaries, while the `nativelink` parent process is still alive and connected to `headcrash:50061` (`local_worker.rs:914-960`).
   - `RunningActionsManagerImpl` catches child signal termination, maps any signal death to `EXIT_CODE_FOR_SIGNAL = 9` (`nativelink-worker/src/running_actions_manager.rs:104, 3529`), and sends a normal **`ExecuteResult { exit_code: 9 }`** to the hub! (This exact `(Exit 9)` symptom during worker restarts is already noted in `.buildkite/linux-agents-runbook.md:254`).
   - Because the hub sees a completed `ActionResult` with `exit_code == 9` rather than a worker disconnect, **`max_worker_loss_retries` is bypassed**. (`upload_ac_results_strategy` defaults to `SuccessOnly` at `cas_server.rs:1173, 1252`, so `exit_code: 9` does **not** poison `SHARED_AC`, and Bazel's `--flaky_test_attempts=2` provides one client-level retry, but a second preemption or `--flaky_test_attempts=1` fails the build).
   - **Fix (config + systemd unit only):**
     - Set `drain_on_shutdown: true` in Spot `worker.json5`. On `SIGTERM`, `local_worker.rs:932-955` sends `GoingAwayRequest { drain: true }` (immediately removing the worker from new dispatches on the hub) and waits for in-flight tests without killing children.
     - Set `KillMode=process`, `TimeoutStopSec=25s`, `FinalKillSignal=SIGKILL` in Spot `nativelink-worker.service`, triggered by a 1 s local poller watching Azure IMDS Scheduled Events (`http://169.254.169.254/metadata/scheduledevents?api-version=2020-07-01`, which provides a 30 s `Preempt` notice before VM freeze/termination).
     - Tests with `< 25 s` remaining finish and upload cleanly during the drain window. Tests still running at `25 s` are untouched until systemd sends `SIGKILL` **only** to `nativelink`; kernel `PR_SET_PDEATHSIG` from `bwrap --die-with-parent` (`linux_remote_action_sandbox.sh:81`) reaps the isolated test PID namespaces, the worker's TCP socket closes with `RST`/`FIN`, and the hub immediately requeues those unfinished tests via `UpdateWithDisconnect` with **zero `(Exit 9)` reports**.

```mermaid
sequenceDiagram
    participant IMDS as "Azure IMDS (30s Preempt)"
    participant Sysd as "systemd (KillMode=process)"
    participant NLW as "Spot nativelink (drain_on_shutdown=true)"
    participant Bwrap as "bwrap (--die-with-parent)"
    participant Hub as "headcrash Hub (MAIN_SCHEDULER)"

    IMDS->>Sysd: Preempt event -> systemctl stop
    Sysd->>NLW: SIGTERM (only to nativelink PID)
    NLW->>Hub: GoingAwayRequest { drain: true }
    Note over Hub: Stops new dispatches to Spot worker
    alt Test finishes within 25s
        Bwrap-->>NLW: exit 0 + test.log/test.xml
        NLW->>Hub: Upload CAS/AC + ExecuteResult (exit 0)
        NLW->>Hub: Close stream cleanly
    else Test still running at TimeoutStopSec=25s
        Sysd->>NLW: SIGKILL (nativelink PID dies)
        NLW--xHub: TCP RST/FIN (no Exit 9 sent)
        Note over Bwrap: Kernel SIGKILL via --die-with-parent
        Hub->>Hub: worker_disconnected -> UpdateWithDisconnect
        Note over Hub: Immediate requeue (worker_losses + 1 of 6)
    end
```

2. **Linux `worker.json5` HTTP/2 keepalive omission (`GAP`):**
   - `worker-macos.json5:69-81` sets `timeout: 5`, `http2_keepalive_interval_s: 10`, `http2_keepalive_timeout_s: 20` on `scheduler_endpoint` and `cas_endpoint`.
   - `headcrash-worker/worker.json5:31, 49` omits them (safe on loopback, unsafe over WAN/Tailscale): `local_worker.rs:124-125` defaults to `30 s + 20 s = 50 s`, slower than `hub.json5`'s `worker_timeout_s: 30`. Spot `worker.json5` must set `timeout: 15`, `http2_keepalive_interval_s: 10`, `http2_keepalive_timeout_s: 20`, and `experimental_remote_cache_compression: true`.

---

## 4. Cache-key impact comparison

REAPI `Action` digests hash `command_digest`, `input_root_digest`, `timeout`, `do_not_cache`, `salt`, and `Action.platform` (`RemoteExecutionService.java:543-566`), while `Command` digests hash `arguments`, `environment_variables`, `output_paths`, `working_directory`, and `Command.platform`. Mutations performed on the hub by `ExecutionServer::build_action_info` or `PropertyModifierScheduler` happen **after** `Action` digest computation and `AC_MAIN_STORE` lookup, so they **never** alter Action Cache keys.

| Approach                                                                                                               | macOS compile & test AC keys     | Linux compile / link / Clippy / genrule AC keys | Linux `TestRunner` AC keys                                              | `--remote_default_exec_properties=worker-host=<name>`                     | Cross-tier AC sharing (local Linux ↔ Spot)           |
| ---------------------------------------------------------------------------------------------------------------------- | -------------------------------- | ----------------------------------------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------------- | ---------------------------------------------------- |
| **Option A (Recommended):** Hub classifies `RequestMetadata.action_mnemonic == "TestRunner"` + `Priority`-aware LRU    | **Unchanged (100 % hit parity)** | **Unchanged (100 % hit parity)**                | **Unchanged (100 % hit parity)**                                        | **Works unchanged**                                                       | **100 % shared** (identical `OSFamily=linux` digest) |
| **Option B (No hub code):** Bazel Linux `platform(exec_properties = {"OSFamily": "linux", "test.spot_eligible": "1"})` | **Unchanged (100 % hit parity)** | **Unchanged (100 % hit parity)**                | **One-time invalidation** (`spot_eligible=1` added to `Platform` proto) | **Silently dropped** unless `--extra_execution_platforms=` is also passed | **100 % shared** after one-time re-keying            |

Option A strictly dominates Option B on both cache stability (`0` invalidated digests anywhere) and operational safety (`worker-host=<name>` behavioral gates continue to work without special flags).

---

## 5. Control-plane, observability, and security blockers

Even with scheduler routing solved, connecting a dynamic Spot VM to `headcrash` today will trip four static-fleet assumptions in the repository:

1. **`release/controller.py` `fleet_ready` blocks rollouts when worker count != 13 (`tools/remote-execution/nativelink/release/controller.py:259-269`):**
   - Before every automated worker deploy (`NATIVELINK_WORKER_AUTO_ROLLOUT=1` on post-merge `main`), `fleet_ready` requires `set(actual) == expected and len(actual) == len(expected)` against the 13 static entries in `release/hosts.json`.
   - If a Spot VM is connected and **not** in `hosts.json`, `len(actual)` is 14 or 15 → `fleet_ready` aborts the rollout; after 2 consecutive rollout failures `worker_policy.py` (`FAILURE_LIMIT = 2`) trips the `nl-worker-rollout-failed` Grafana alert. If a Spot VM **is** in `hosts.json` and is preempted or stopped, SSH deploy and registration checks fail.
   - **Fix:** Partition connected workers in `controller.py` / `health.py` by `properties.get("worker_tier") != "spot"` (or an `ephemeral_worker_prefixes: ["az-spot-"]` field in `hub.json`) so static rollouts verify exact equality over the 13 static workers while Spot VMs boot from an immutable cloud-init script pulling the pinned release bundle.
2. **`hub-health.sh`, `worker-slots-exporter.py`, and Grafana `nl-hub-workers-below-normal` (`tools/remote-execution/nativelink/hub-health.sh:214-216, 258-277`, `grafana/alerting/nativelink-hub.yaml:174-230`):**
   - `hub-health.sh` checks `workers < expected_workers` (`13`), and `nl-hub-workers-below-normal` alerts when `sum(nativelink_hub_workers_connected) < 13`. Leaving the threshold at `13` means **1 connected Spot worker masks 1 dead office worker (`12 + 1 = 13`)**; raising it to `15` pages whenever Azure reclaims a Spot VM.
   - Additionally, `hub-health.sh:260, 275-277` fails health checks when `"Worker timed out, removing from pool"` exceeds `NL_HEALTH_MAX_FORCED_EVICTIONS=2` in 600 s (whereas Grafana's `nl-hub-sched-timeouts-evictions` at `nativelink-hub.yaml:231-285` sums only `kill_ack_evictions` and `scheduler_action_timeouts`, not `silence_evictions`). If 2 Spot VMs suffer a hard hypervisor yank twice in 10 minutes, `hub-health.sh` fails.
   - **Fix:** Label `nativelink_hub_workers_connected` and `nativelink_hub_worker_slots_*` by `tier="local"|"spot"` in `worker-slots-exporter.py` (reading `worker_tier` from `/status`), keep the `< 13` alert scoped to `tier="local"`, and attribute `Worker timed out, removing from pool` log lines by `worker_id` prefix so `az-spot-*` preemptions are tracked in a dedicated `spot_preemptions_total` counter rather than failing static hub health.
3. **CI preflight `linux-sandbox-drift.py` fails closed on unreachable URLs (`.buildkite/steps/ci-env.sh:65-85`, `.buildkite/steps/linux-sandbox-drift.py:1-140`):**
   - Before every remote Linux Buildkite step, `linux-sandbox-drift.py` fetches HTTP `/status` (`nativelink-sandbox-sync.py` port `9111`) from every worker in `CI_LINUX_SANDBOX_STATUS_URLS` and exits non-zero (blocking CI) if any listed host is unreachable or drifted.
   - **Fix:** Never add ephemeral Spot VMs to static `CI_LINUX_SANDBOX_STATUS_URLS`. Instead, enforce sandbox parity **fail-closed before registration** on the Spot VM itself via `ExecStartPre=/usr/bin/python3 %h/nativelink/sandbox-sync.py --require-current` in `nativelink-worker.service` (plus the 2-minute `nativelink-sandbox-sync.timer`). If a Spot VM cannot sync `tools/test-sandbox/linux_remote_action_sandbox.sh` from `origin/main` or fails the `bwrap` namespace self-test, `nativelink-worker.service` refuses to start and never joins `headcrash`.
4. **Network exposure and runtime host parity:**
   - Do **not** expose `headcrash:50051` or `headcrash:50061` to the public internet (both ports are unauthenticated plaintext gRPC). Join Spot VMs to Tailscale using a short-lived, single-use/ephemeral tagged auth key (`tag:rbe-spot-worker`) restricted by Tailscale ACLs to **outbound TCP `headcrash:50051` and `headcrash:50061` only** (zero access to `headcrash:50071`, SSH on office hosts, or any other tailnet node).
   - Provision Spot VMs with **Ubuntu 26.04 LTS (`resolute`) x86_64** matching `empiricist` / `ethicsgradient` (`tools/remote-execution/README.md:56`), `sysctl kernel.apparmor_restrict_unprivileged_userns=0` (required by unprivileged `bwrap --unshare-user` / `--unshare-pid`), `bubblewrap`, and the audited `/usr/bin` runtime toolset so test actions observe identical glibc, kernel userns behavior, and `/usr` bind-mounts without tainting `SHARED_AC`.

---

## 6. Recommended smallest viable architecture

```mermaid
flowchart LR
    BZ["Bazel 9.3.3 Linux CI (OSFamily=linux + RequestMetadata.action_mnemonic)"] --> EX["headcrash ExecutionServer (synthesizes spot_eligible=1 iff linux + TestRunner + no worker-host)"]
    EX --> PM["PropertyModifierScheduler (adds local_only=1 & worker_tier=local; strips local_only iff spot_eligible=1)"]
    PM -->|"Compile / Link / Clippy / Genrule (local_only=Exact 1)"| LOC["5 Local Linux Workers (65 slots: local_only=1, worker_tier=local)"]
    PM -->|"TestRunner: Priority 1 (slots 1..65)"| LOC
    PM -->|"TestRunner Spillover: Priority 0 (slots 66..97)"| SPOT["1-2 Azure Spot D16ads_v5 (16-32 slots: NO local_only, worker_tier=spot)"]
```

### 6.1 Hub patch (~25 lines in `tools/remote-execution/nativelink/patches/`)

Add one focused patch (`patches/spot-test-routing.patch`, applied by `build-worker.sh` alongside `hub-cpu-default-test.patch` and `workload-metrics.patch`) with unit tests:

1. **`nativelink-scheduler/src/api_worker_scheduler.rs` (~6 lines):** Update `WorkerAllocationStrategy::LeastRecentlyUsed` to select `.min_by_key(|(_, w)| usize::MAX - priority_matches(platform_properties, w))` over `workers_iter.rev()`, giving strict priority-tier spillover with exact LRU round-robin inside every tier.
2. **`nativelink-service/src/execution_server.rs` (~18 lines):** In `InstanceInfo::build_action_info` (`execution_server.rs:311-328`), inspect `BAZEL_METADATA_KEY` (`RequestMetadata.action_mnemonic`). When `platform_properties.get("OSFamily").map(String::as_str) == Some("linux")`, `!platform_properties.contains_key("worker-host")`, and `action_mnemonic == "TestRunner"`, insert `platform_properties.insert("spot_eligible".to_string(), "1".to_string())`.
   - **Fail-closed property:** Missing `RequestMetadata`, non-Bazel clients, empty mnemonics, `Rustc` (including test-binary compilation), `Clippy`, `Genrule`, `RustdocTest` launcher generation, macOS actions, and `worker-host`-pinned probes all omit `spot_eligible`, keeping `local_only = Exact("1")`.
   - _(Note on explicit Spot canary probing: when `worker-host` starts with `"az-spot-"`, also insert `spot_eligible = "1"` — or gate via a dedicated `allow-spot-probe=1` property — so the operator's `//tools/test-sandbox/...` canary command can target `worker-host=az-spot-1` for `TestRunner` while `Rustc` compile actions for that test still stay on local Linux unless already cached!)_

### 6.2 Hub and worker configuration shape

- **`hub.json5` (`MAIN_SCHEDULER`):**
  - `supported_platform_properties`: add `local_only: "exact"` and `worker_tier: "priority"` alongside `cpu_count: "minimum"` and `OSFamily: "exact"`.
  - `property_modifier.modifications`: prepend `add local_only="1"`, `add worker_tier="local"`, the `spot_eligible="1"` → strip-`local_only` replacement sequence (section 3.1), and existing `cpu_count = "4"` default.
- **Static worker configs (`worker-macos.json5`, `headcrash-worker/worker.json5`, `release/hosts.json` templates):**
  - Add `local_only: { values: ["1"] }` and `worker_tier: { values: ["local"] }`.
- **Azure Spot `Standard_D16ads_v5` worker config & host layout:**
  - Format and mount the 600 GiB local ephemeral NVMe temp disk at `/mnt/nativelink-ephemeral` on boot (`FilesystemStore` `content_path`/`temp_path` at `/mnt/nativelink-ephemeral/cas` with `150 GB` cap + `work_directory` at `/mnt/nativelink-ephemeral/work`, leaving >400 GiB scratch headroom for concurrent `--tmpfs` / `TEST_TMPDIR` artifacts).
  - `platform_properties`: `cpu_count: { values: ["16"] }`, `OSFamily: { values: ["linux"] }`, `worker_tier: { values: ["spot"] }`, `worker-host: { values: ["az-spot-1"] }` — **`local_only` intentionally omitted**.
  - `drain_on_shutdown: true`, `experimental_remote_cache_compression: true`, `scheduler_endpoint` & `cas_endpoint` `http2_keepalive_interval_s: 10`, `http2_keepalive_timeout_s: 20`, `timeout: 15`.
  - `nativelink-worker.service`: `ExecStartPre` fail-closed `sandbox-sync.py --require-current`, `KillMode=process`, `TimeoutStopSec=25s`, `FinalKillSignal=SIGKILL`, companion `azure-imds-preempt-drain.service` polling IMDS Scheduled Events every `1 s`.

---

## 7. Phased canary and instant rollback plan

### 7.1 Phased canary rollout

1. **Phase 0 — Offline unit tests & control-plane prep (no infra changes):**
   - Land the ~25-line hub patch with unit tests covering: (a) non-test `local_only` exclusion when Spot omits `local_only`, (b) `Priority`-aware `LeastRecentlyUsed` keeping dispatches `1..65` on local Linux and round-robining `66+` across Spot without changing macOS LRU order, and (c) `RequestMetadata.action_mnemonic` synthesis only for `"TestRunner"`.
   - Land `worker_tier != "spot"` filtering in `release/controller.py`, `hub-health.sh`, and `worker-slots-exporter.py`, validated via `bazel test //tools/remote-execution/...`.
2. **Phase 1 — Static fleet property rollout + side-by-side hub canary (`headcrash`, 0 Spot VMs):**
   - Roll out `local_only: ["1"]` and `worker_tier: ["local"]` to the 13 static workers via `nativelink-deploy` (harmless `Unknown` keys to the running hub).
   - Start a side-by-side canary hub instance on non-production ports on `headcrash` (`release/README.md` canary procedure) and verify health, then approve `nativelink-hub-deploy`. Verify 13/13 static workers register with `tier="local"` and CI runs with 0 % cache-hit drop.
3. **Phase 2 — Single `Standard_D16ads_v5` Spot worker (`az-spot-1`) quarantined probe:**
   - Boot `az-spot-1` initially with an extra quarantine property or before unpinned traffic overflows, or probe directly while local load is low:
     - **Positive sandbox behavioral gate:** Run `bazel test --config=ci-linux --config=ci-remote-linux --nocache_test_results --remote_default_exec_properties=OSFamily=linux --remote_default_exec_properties=worker-host=az-spot-1 //tools/test-sandbox/...` and confirm every sandbox isolation assertion passes on `az-spot-1`.
     - **Negative non-test exclusion gate (must fail closed):** Run a cold `Genrule` or `Rustc` build with `--remote_default_exec_properties=OSFamily=linux --remote_default_exec_properties=worker-host=az-spot-1` and verify `MAIN_SCHEDULER` refuses placement (`unsatisfiable` / 0 non-test dispatches to `az-spot-1` in `nativelink_workload_*` metrics because `local_only=Exact("1")` is unsatisfied).
     - **Induced graceful drain & hard-kill preemption test:** While running a 60 s `TestRunner` workload on `az-spot-1`, trigger (1) the IMDS `Preempt` drain path (`systemctl --user stop nativelink-worker`) and (2) an immediate `kill -9` / Tailscale interface drop, verifying `0` `(Exit 9)` build failures, `worker_losses` increment + transparent requeue on `headcrash`, and static `nl-hub-workers-below-normal` remaining green.
4. **Phase 3 — 1-worker live spillover soak (48 hours):**
   - Leave `az-spot-1` in the live spillover tier for 48 hours. Monitor `headcrash` WAN uplink TX bandwidth (`SHARED_CAS` reads by `az-spot-1`), `az-spot-1` NVMe CAS hit rate, queue wait p50/p95, `TestRunner` pass-rate parity vs local Linux workers (watching for any environment drift poisoning `SHARED_AC`), and Spot eviction requeue counts.
5. **Phase 4 — Scale to 2 `Standard_D16ads_v5` workers (`az-spot-1`, `az-spot-2`):**
   - Add `az-spot-2` (+32 total spillover test slots above the 65 local slots) and verify `Priority`-aware LRU alternates spillover evenly across `az-spot-1` and `az-spot-2` while office uplink TX remains within link headroom.

### 7.2 Rollback (zero commits, zero hub restarts, < 30 seconds)

Because all 65 local Linux slots remain eligible for every Linux `TestRunner` action and share identical Action Cache keys with Spot workers:

1. **Immediate drain (< 30 s):** Stop `nativelink-worker.service` on `az-spot-1` / `az-spot-2` (or deallocate the Azure Spot VM scale set / revoke the `tag:rbe-spot-worker` Tailscale key).
2. `drain_on_shutdown: true` + `KillMode=process` drains short tests for up to `25 s` and cleanly requeues any remaining tests onto the 5 local Linux workers via `UpdateWithDisconnect`.
3. **No Bazel flag revert, no hub config edit, no `headcrash` restart, and no Action Cache flush is required.** If a test ever recorded a bad `exit 0` result due to a Spot host image defect before rollback, only affected targets need `--nocache_test_results` once after Spot VMs are disconnected.

---

## 8. Follow-up code changes to file separately

Per investigation scope, no production files were edited in this PR. The implementation splits cleanly into four small, independently testable PRs:

1. **NativeLink hub patch: `Priority`-aware `LeastRecentlyUsed` + `RequestMetadata` `TestRunner` classification** — Add `tools/remote-execution/nativelink/patches/spot-test-routing.patch` (~25 lines across `api_worker_scheduler.rs` and `execution_server.rs` plus Rust unit tests), wire into `tools/remote-execution/nativelink/build-worker.sh`, and update `hub.json5`, `worker-macos.json5`, `headcrash-worker/worker.json5`, and `tests/config_test.sh` for `local_only: "exact"` and `worker_tier: "priority"`.
2. **Release controller and hub health/metrics ephemeral-worker support** — Teach `tools/remote-execution/nativelink/release/controller.py` (`fleet_ready`), `hub-health.sh`, `worker-slots-exporter.py`, and `grafana/alerting/nativelink-hub.yaml` to partition `worker_tier == "spot"` (`az-spot-*`) from the 13 static local workers so Spot scale-in/preemption never blocks static worker deploys or masks a dead office worker.
3. **Azure Spot Linux worker unit, NVMe config, and IMDS preemption drain helper** — Add a `tools/remote-execution/nativelink/azure-spot-worker/` bundle containing the 16-slot NVMe `worker.json5` (`drain_on_shutdown: true`, HTTP/2 `10 s / 20 s` keepalives, `worker_tier: ["spot"]`, no `local_only`), `nativelink-worker.service` (`KillMode=process`, `TimeoutStopSec=25s`, fail-closed `ExecStartPre` `sandbox-sync.py`), and the local IMDS Scheduled Events `Preempt` poller + cloud-init provisioning runbook for Ubuntu 26.04 (`Standard_D16ads_v5`) with `tag:rbe-spot-worker` Tailscale ACL rules.
4. **Workload metrics dimension by worker tier** — Extend `workload-metrics.patch` / `worker-slots-exporter.py` to export test-spillover share, Spot NVMe CAS egress bytes from `headcrash`, and Spot preemption requeue counts on the NativeLink Grafana dashboard.
