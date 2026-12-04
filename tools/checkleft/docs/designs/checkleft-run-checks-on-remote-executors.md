# Checkleft remote execution: move complete invocations, preserve result semantics

- Date: 2026-12-04
- Status: proposed architecture; local baseline measured, remote implementation and after measurements not yet available.
- Project: checkleft: run checks on remote executors.
- Location: `tools/checkleft/docs/designs/`, the existing home of checkleft designs.
- Source baseline: `0d3011332398`; workload commits are listed below.

The central bet is that moving the **complete check invocation**, including WASM loading, teardown, and tool execution, saves materially more laptop CPU than moving guest code alone. Choose a direct Remote Execution API (REAPI) client with action caching, while retaining checkleft's existing selection, policy, findings, rendering, and exit-code semantics.

## Verdict

Recommend option 3 plus action caching, with remote-only execution when a remote backend is configured. The measurements support moving invocation work off the laptop, including on cache misses; they do **not** establish a measured performance advantage of option 3 over option 2. The choice between those two is architectural: checkleft already schedules runtime-defined check instances and filesystem capabilities, whereas a Bazel execution backend would also need to express those changing instances and snapshots as a Bazel action graph.

This is a design-only change. It changes no deployed behavior. Before enabling the backend by default, the implementation must produce the missing remote measurements and pass the genuine CLI-to-cluster parity gate described below.

## Goals

- Move check execution from developer and agent laptops to the existing remote build cluster, including execution on action-cache misses.
- Preserve which checks run and their findings, output formats, severity, exclusions, bypass handling, fixability, and exit codes for the same inputs and configuration.
- Preserve ordinary `checkleft run`, full-tree `checkleft run --all`, and CI scoping, including merge-queue and missing-base behavior.
- Reuse the cluster's endpoint, authentication, CAS, action cache, native platforms, and execution sandbox. Keep all caches enabled.
- Demonstrate reduced local CPU on the same small Rust, Swift, documentation, and large-change workloads; account separately for bootstrap, queueing, transfer, and execution.

## Non-goals

- Moving `checkleft fix` writes to remote machines, redesigning checks, changing their rules, or relaxing repository checks.
- A new scheduler, persistent check service, cluster deployment, replacement remote cache, or unrelated local performance cleanup.
- Cross-compiling native runners, treating `.cwasm` as platform-independent, or making every arbitrary host command hermetic automatically.
- Changing ordinary runs into `--all`, uploading Git/Jujutsu repositories or home directories, or forwarding GitHub credentials to workers.

## Measurement study

### Question and method

This study compares the suitability of local execution with shared results, Bazel actions, and direct REAPI execution. It measures the existing local path before choosing, rather than testing only whether a preferred remote client works. No remote prototype was built, so comparisons of remote latency or implementation complexity below are explicitly reasoning, not benchmark results.

The machine was an Apple M2 Max MacBook Pro, 64 GiB RAM, macOS 27.0.1. Every run used the workspace's repobin-managed `bin/checkleft`, version `0.1.0-alpha.8`, optimized target `//tools/checkleft:checkleft_opt`, with ordinary `run` arguments and `RUST_LOG=checkleft=debug`. Repobin and Bazel caches and the existing WASM AOT cache remained enabled. All logged component loads were AOT hits. No cache was cleared or bypassed.

The fixed checkleft binary SHA-256 was `bb5b62aed221f6407ae154b66edb36d3ca8e270249ca8d49942606480e8b8c64`. The bundled WASM artifact SHA-256 was `aea698116ff4e387781d1a8ed56970bbafb639d3a9ee28e66275d7fe83716c46`. Historical workloads retained their original source and CHECKS configuration, while using this same binary.

To reproduce an actual pre-push changeset without changing implementation files, an ignored secondary jj workspace held a duplicate of each already-merged commit on its original parent. The duplicate is outside main's ancestry, so ordinary change detection finds the parent as the merge base and checks exactly that commit's changes. The publication workspace was never repositioned. These are replays of real merged changes, not claims to have observed their original pre-push sessions; PR description lookup was unavailable on the unbookmarked duplicates.

| Workload      | Public change                                           | Commit         | Files | Shape                                                |
| ------------- | ------------------------------------------------------- | -------------- | ----: | ---------------------------------------------------- |
| Small Rust    | [mono#4222](https://github.com/spinyfin/mono/pull/4222) | `c59ba9ecdbd4` |     2 | 27 added / 14 removed lines                          |
| Swift app     | [mono#4232](https://github.com/spinyfin/mono/pull/4232) | `bdab1014cb4b` |     5 | Four Swift files and `test_shards.bzl`               |
| Documentation | [mono#4206](https://github.com/spinyfin/mono/pull/4206) | `c174e3937aac` |     1 | Existing design markdown, 18 added / 5 removed lines |
| Large change  | [mono#4217](https://github.com/spinyfin/mono/pull/4217) | `0ab4285c4b48` |    30 | Rust changes, 4,656 added / 101 removed lines        |

For each workload, three sequential invocations were timed with `/usr/bin/time -lp`. The command shape was:

```sh
env BUILD_WORKING_DIRECTORY=/absolute/path/to/replay RUST_LOG=checkleft=debug \
  /usr/bin/time -lp /absolute/path/to/publication-workspace/bin/checkleft run
```

`BUILD_WORKING_DIRECTORY` uses the existing invocation-root support in `src/main.rs`; the shim still builds from the publication checkout. There were no scope, base-ref, or output-format flags. All 12 runs exited 0 and returned 25 check result records, including configured checks with no applicable files. The formatter and lint rows below identify which external tools actually did work.

### End-to-end wall and CPU baseline

CPU is user plus system time of the command and its waited-for descendants, in seconds. It is not CPU utilization or wall time. A pre-existing Bazel server is not a child whose entire CPU is charged here; these are warm command measurements, not full machine accounting. No inference about other processes' ownership was made.

| Workload      | Run 1 wall / CPU | Run 2 wall / CPU | Run 3 wall / CPU |
| ------------- | ---------------: | ---------------: | ---------------: |
| Small Rust    |     26.68 / 3.77 |      3.24 / 3.67 |      2.80 / 3.76 |
| Swift app     |      3.93 / 3.80 |      8.13 / 4.49 |      3.38 / 3.80 |
| Documentation |      3.61 / 4.94 |      3.51 / 4.88 |      3.54 / 4.84 |
| Large change  |      9.05 / 9.22 |      6.97 / 9.24 |      6.97 / 8.67 |

The first Rust run spent 25.568 seconds inside the `format/rust` envelope, versus 1.167 and 0.999 seconds on subsequent runs, with almost unchanged CPU. This is an observed tool-resolution/invocation wait, **not** evidence that rustfmt computation consumed 25 seconds; the current log does not split provisioning from child execution. Swift run 2 is retained as observed variation, not silently removed: its slowest component load took 5.743 seconds and buildifier envelopes took 3.534–3.681 seconds.

### Where the wall time goes

Ranges below cover all three runs, in milliseconds. Startup ends at `building runner for run`; runner initialization ends at `resolving changeset for run`; diff/context ends at `resolved changeset for run`; applicability ends at `scheduled check execution`. These named trace boundaries are reproducible but are not disjoint categories of CPU instructions.

| Phase                                                              | Small Rust | Swift app | Documentation | Large change |
| ------------------------------------------------------------------ | ---------: | --------: | ------------: | -----------: |
| Startup, VCS detection and base selection                          |    139–144 |   141–204 |       136–273 |      140–141 |
| Runner/config initialization, including tracked-file enumeration   |     95–113 |    86–150 |        82–133 |        83–94 |
| Diff construction and commit/PR context resolution                 |    506–514 |   500–709 |       481–622 |      562–619 |
| Check discovery and applicability scheduling                       |      24–38 |     24–74 |         23–26 |        27–28 |
| AOT artifact load, per component invocation                        |      4–504 |   3–5,743 |        46–419 |     28–1,930 |
| Whole-tree glob walk for filesystem setup                          |      36–46 |    41–106 |         36–53 |        48–59 |
| `md/link-integrity` filesystem/setup envelope, including that walk |      47–57 |    51–139 |         46–82 |        71–94 |
| Input lowering and instantiation, each logged call                 |         <1 |        <1 |            <1 |           <1 |

The last row is a timer-resolution bound, not zero cost. These selected changes do not exercise base-content-heavy checks. `proto/breaking` opts into base content but has no applicable proto files here; `file/ifchange` is another base-content consumer and belongs in the parity corpus. The older [input-timeout investigation](../investigations/component-input-timeout.md) identified repeated base reads; current `LocalSourceTree` memoizes them and uses `jj file show --ignore-working-copy`. Do not carry the older 24–49 second input-loading figures forward as a current baseline.

The following is **guest call elapsed time**, excluding component load, preparation, and teardown. A `0` means a reported duration below one millisecond. The shared `text/forbidden-pattern` definition has six configured instances; its trace identifies the definition rather than the configured alias, so their sum is reported explicitly instead of inventing per-alias guest timings.

| WASM check definition                      | Small Rust, ms | Swift app, ms | Documentation, ms | Large change, ms |
| ------------------------------------------ | -------------: | ------------: | ----------------: | ---------------: |
| `text/forbidden-pattern`, sum of six calls |            6–9 |          7–60 |               3–5 |           58–169 |
| `change/file-count`                        |              0 |             0 |                 0 |                0 |
| `file/size`                                |            0–6 |          2–28 |                 0 |            14–82 |
| `file/forbidden-path`                      |              0 |             0 |                 0 |              0–1 |
| `proto/breaking`                           |              0 |             0 |                 0 |                0 |
| `rust/giant-structs`                       |            5–6 |             0 |                 0 |          190–510 |
| `md/link-integrity`                        |              0 |             0 |              2–13 |                0 |

The six pattern instances are `boss-ism/file-text-leakage`, `boss-ism/hardcoded-claude-driver-fallback`, `boss/explicit-work-transactions`, `boss/no-legacy-filehandle-write-api`, `git/no-init-named-branch-flags`, and `boss-ism/pr-text-leakage`. Built-in checks were sub-millisecond or inapplicable on these workloads. No Swift formatter was selected by this Swift changeset's configuration; buildifier ran on its `.bzl` file.

| External-tool check envelope | Small Rust, ms | Swift app, ms | Documentation, ms | Large change, ms |
| ---------------------------- | -------------: | ------------: | ----------------: | ---------------: |
| `format/rust` / rustfmt      |     999–25,568 |  Inapplicable |      Inapplicable |      5,117–7,259 |
| `format/bazel` / buildifier  |   Inapplicable |   1,584–3,534 |      Inapplicable |     Inapplicable |
| `lint/bazel` / buildifier    |   Inapplicable |   1,548–3,681 |      Inapplicable |     Inapplicable |
| `format/oxc` / oxfmt         |   Inapplicable |  Inapplicable |         649–1,155 |     Inapplicable |
| `lint/oxc` / oxlint          |   Inapplicable |  Inapplicable |      Inapplicable |     Inapplicable |

Checks run concurrently, so summing their envelopes would overstate wall time. These envelopes include tool resolution, invocation, and output transformation. `format/rust` is the heaviest end-to-end check on the large workload; `rust/giant-structs` is its heaviest guest call. On the smaller workloads, component lifetime costs can exceed both tool time and guest time.

### CPU attribution

An additional invocation per workload sampled the launched command's `proc_pid_rusage` counters approximately every millisecond, aligned to the same trace boundaries. `ri_user_time`, `ri_system_time`, and child counters were converted from Mach ticks using the measured timebase, 125/3 nanoseconds per tick. Values are rounded to hundredths of a CPU-second. Sampling boundaries, process exit, and child reaping make these approximate; they are separate runs from the wall-time table.

| Accounted CPU interval                                    | Small Rust | Swift app | Documentation | Large change |
| --------------------------------------------------------- | ---------: | --------: | ------------: | -----------: |
| Startup/base selection, parent plus children              |       0.08 |      0.08 |          0.08 |         0.08 |
| Runner/config initialization, parent plus children        |       0.37 |      0.23 |          0.27 |         0.34 |
| Diff and description context, parent plus children        |       1.03 |      1.16 |          1.17 |         1.12 |
| Applicability interval, parent plus reaped children       |       0.21 |      0.03 |          0.02 |         0.22 |
| Scheduled execution through completion, parent            |       2.28 |      1.92 |          2.09 |         2.99 |
| Scheduled execution through completion, reaped children   |       0.18 |      0.19 |          1.12 |         4.17 |
| Final sampled parent + child CPU, including launch/finish |       4.20 |      3.67 |          4.80 |         8.97 |

The child row after scheduling is a useful tool-cost observation for these workloads, but not an exact per-tool attribution: it includes provisioning clients and reaping can cross a boundary. In particular, some child accounting falls into the applicability interval on Rust and large runs. The parent execution row includes guest work, filesystem reads, loading, hashing, policy, and teardown. File reading inside a guest or loader is included in those phases; no exclusive total for all file I/O is available from the existing diagnostics.

Four further `xcrun xctrace record --template 'Time Profiler' --launch -- …` invocations profiled the actual command; all target processes exited 0. The exported `time-profile` tables contain the following **CPU sample weights**, in milliseconds, for inclusive stack categories. They exclude child processes and are statistical weights, not a second exact CPU clock. Categories below are selected evidence and do not sum to the entire trace.

| Parent-process stack category                          | Small Rust | Swift app | Documentation | Large change |
| ------------------------------------------------------ | ---------: | --------: | ------------: | -----------: |
| Total sampled weight                                   |      2,482 |     2,002 |         1,724 |        2,987 |
| Package resolution, including artifact hashing         |         76 |       129 |            47 |          671 |
| AOT loading                                            |        314 |       230 |           177 |          256 |
| Component setup/call stack                             |         19 |        14 |            11 |          195 |
| `__deregister_frame` during component lifetime cleanup |      1,615 |     1,255 |         1,160 |        1,261 |
| Source-tree/VCS host stacks, excluding child CPU       |         58 |        63 |            61 |          110 |

The teardown figures are a diagnostic lead, not a promise that the same cost exists on Linux or that caching one component locally solves the entire project. A separate three-second `sample` of the large command also found component-deserialization lock waits. Waiting-thread samples were not counted as CPU in the table above.

Reproduction evidence was kept in ignored `.codex/` logs, trace exports, and JSON summaries; the durable observations and methods are recorded here because scratch paths will not survive workspace recycling. `src/main.rs`, `src/runner.rs`, `src/external/runtime.rs`, and `src/source_tree.rs` define the trace boundaries. The absence of exact per-alias guest CPU or exclusive I/O CPU is a measurement limitation, not evidence that either is free.

## Alternatives considered

| Approach                                          | What the measurements support                                                                                                                                 | Decision and checkable trade-off                                                                                                                                                                                                                                                                                                                                        |
| ------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1. Shared result cache; execute locally on a miss | A hit could avoid both the measured parent execution CPU and tool descendants. AOT hits alone plainly do not do that.                                         | Not the end state: a newly edited input still incurs the measured local execution cost. This conflicts with moving execution off laptops on misses. Result caching is retained as part of option 3.                                                                                                                                                                     |
| 2. One Bazel action per check invocation          | Can move the same costly execution boundary and reuse mature CAS, authentication, retries, and action caching. No measurement here disproves its performance. | Not selected: runtime CHECKS configuration, dirty files, PR text, removed/base files, and dynamic declared-file discovery require generated action inputs and an additional invocation-to-Bazel graph adapter. The adapter would have to preserve checkleft's grouping and audit semantics. This is feasible, but adds a second scheduling representation for this CLI. |
| 3. Direct REAPI client plus action cache          | Moves loading, teardown, hashing at execution, and external tools on misses as well as hits. Local VCS/context work remains.                                  | Selected: serialize checkleft's scheduled invocation directly into an action. Cost: checkleft must own a conforming client, content closure, retry/reconnect behavior, and credential handling. This is not a measured latency win over option 2.                                                                                                                       |
| One remote action for the entire run              | Minimizes dispatch overhead and naturally keeps whole-run policy together.                                                                                    | Not selected: changes to unrelated checks or input groups invalidate every result, and an all-tree failure/retry becomes the unit of work. Per-invocation actions retain the existing grouping and independent cacheability. Shared CAS uploads amortize their common inputs.                                                                                           |

Bazel already builds the checker, its WASM packages, rustfmt, and buildifier. The [Bazel-backed checks design](bazel-repo-local-checks.md) deliberately uses Bazel-produced executables. That precedent remains valid: Bazel is the chosen builder and artifact provider here too. The distinction is between **building pinned tools** and **executing the runtime-selected checks**; nested Bazel builds inside executor actions are not required by either remote-execution option.

There is no recorded choice in the inspected checkleft designs for remote-only versus fallback. It is an open product trade-off resolved by the recommendation below, not a presumed lost decision. The repository's current Bazel no-automatic-fallback policy is relevant evidence, not a claim that checkleft already adopted it.

## Chosen approach

### Execution boundary and reuse

Keep repository detection, diff/PR context acquisition, CHECKS configuration resolution, applicability, result aggregation, policy, and user-facing rendering in the client. Move each scheduled check group's execution and any guest exclusion-audit calls to a native action runner. Configuration metadata must not require locally loading WASM just to dispatch it: export bundled descriptors during the build; for other component packages, use a cacheable remote metadata-discovery action keyed by package bytes and runner version.

Use the existing `ChangeSet`, `CheckResult`, `Finding`, `SourceTree`, `PathScope`, `DefaultExternalCheckExecutor`, declarative transforms, and progress interfaces. The action request is a versioned serialization of the existing scheduled invocation, not a new check-author API. A check group remains one action, including a declarative `per_file` loop; do not split it into arbitrary per-file actions and change error isolation or de-duplication.

The worker is a separate native executable built against `checkleft_lib`, invoked with request/result paths. It receives no repository-discovery responsibility and cannot invoke `checkleft run` recursively. Its result includes raw findings, fix capability, needed exclusion-audit results, and typed operational errors. The client applies existing host policy exactly once and retains the existing stable final ordering. Local execution uses the same request adapter during parity testing so request serialization is exercised before transport is enabled.

There is no existing general REAPI execution client in the repository. `tools/boss/engine/network-verification` has a capability probe and effective Bazel rc evaluation; `lib/rust/bazel_support` shares canonical source in `tools/checkleft/src/bazel_support.rs`. Extract and reuse the ordered rc evaluation through that shared library, keeping the engine as an exercised consumer. Do not import an engine crate into a checkleft transport library or copy its parser. The new client crate contains transport/CAS/action operations only and accepts already-resolved connection settings. Reuse the existing pinned tonic/prost generation toolchain, with upstream protocol sources pinned externally rather than hand-writing a partial execution protocol.

### Frozen inputs and complete read closure

The load-bearing invariant is **the action key names every byte and environmental fact that can affect the result, and the action can observe only that captured state**. Merely uploading the changed filenames or assigning the same commit SHA does not satisfy it. Dirty and added files, removed paths, directory membership, symlink behavior, configuration imports, base content, PR text, and tool/runtime identities can all change results independently of the head SHA.

Create a per-run immutable snapshot, read/hash each captured file once, and share its CAS blobs across actions. Include explicit path types and directory membership so absence and existence queries are meaningful. Snapshot consistency is required: if a source or config changes during capture, discard the affected capture and retry it; if the tree keeps moving, report that no coherent input could be captured. Never label mixed-version bytes as a pass. Do not rely solely on file mtime as content identity.

The request contains the selected files and old names, change kinds, hunks and precise added-line ranges, line deltas, whole-repo bit, effective check/config source, and all check-visible description fields. The full commit-message range used for bypass policy stays in the host policy context. Capture both the absence of PR text and its unavailable reason; a cache hit must not conceal a failed PR lookup. Base-file missing/error states remain distinct from empty content. Base bytes are read once using the existing memoized `SourceTree` path; workers need no `.git`, `.jj`, or VCS credentials.

| Check/read model                                 | Action closure and execution                                                                                                                                                                                                                                                                        |
| ------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| WASM `modified-only`                             | Selected existing file bytes, required ancestors/types, exact changeset/config, and requested base bytes. Retain the WASI allowlist, including existing rejected-symlink behavior.                                                                                                                  |
| WASM `globs`                                     | Capture the same glob matches and directory-membership view that `SourceTree` currently exposes. Changes in matching names invalidate the closure.                                                                                                                                                  |
| WASM `whole-repo`, including `md/link-integrity` | Capture the current permitted source view, including tracked files that match ignore patterns and eligible untracked files. Do not substitute “tracked files only.” Reject escaping symlinks as today.                                                                                              |
| WASM `declared-files`, including `file/ifchange` | First run discovery remotely with the same modified-only view and base input. Validate returned paths against the host ceiling, capture those paths and their absence/type facts, then run the check with exactly the resulting allowlist. Cache discovery and execution separately.                |
| Built-in Rust checks                             | Execute the same implementation over a snapshot `SourceTree`. Initially use the complete permitted source view for arbitrary `exists`, `glob`, companion BUILD, and config-import reads; narrow it only where the implementation's read contract proves equivalence.                                |
| Declarative format/lint tools                    | Provisioned tool bundle plus effective invocation, source/config closure, ignore files, imported configs, and dependencies. Start conservatively with the permitted source tree; rustfmt's check invocation recursively reads modules, so uploading only changed `.rs` files would change behavior. |
| Exclusion audits                                 | Include the files and configuration those audits read, and return their structured results. Use a conservative complete source view where an audit is broader than the check's primary view; do not leave a hidden local WASM execution path.                                                       |

The documentation snapshot contained 4,677 tracked files totaling 109,750,863 bytes. That is an upper-bound warning about first-upload cost, not a measured remote transfer. `md/link-integrity` currently asks for a whole-repo view even on non-markdown changes. Do not silently change that check's semantics to improve a benchmark. Share hashing/upload work, retain CAS hits, and measure conservative closures before narrowing them.

Ignored build outputs, caches, VCS stores, and home files are not uploaded merely because they exist. A declarative check that reads such inputs must declare and package the required dependency tree before becoming remote-eligible. Ambient host commands, arbitrary external symlink targets, network-dependent checks, or undeclared `node_modules`/plugins have no sound cacheable closure; a configured remote run reports the named unsupported binding rather than silently skipping it or running it on the laptop. Existing local mode remains available for repositories that do not opt into remote execution.

### Runtime and tool provisioning

Reuse `tools/checkleft/wasm/defs.bzl`, `precompile_cwasm.rs`, and the `precompiled_cwasm` target to produce the action runner, bundled components, AOT artifacts, and their manifest. The bundle manifest records platform/architecture, runner and Wasmtime versions, engine/CPU feature settings, component source digest, AOT digest, executable/runfiles digests, and request-schema version. Runtime artifacts are CAS inputs, not software assumed to be installed on workers.

A `.cwasm` file is native executable material. Build it natively for the executor's platform with the same Wasmtime configuration as the runner, validate compatibility, and accept only artifacts from the trusted build/package path. A SHA digest verifies bytes, not the trustworthiness of an arbitrary producer; do not deserialize an untrusted user's precompiled upload. Wasmtime explicitly makes deserialization unsafe for untrusted artifacts and checks compatibility with the engine. See the [Wasmtime deserialization contract](https://docs.wasmtime.dev/api/wasmtime/component/struct.Component.html#method.deserialize). Custom WASM can be validated/precompiled in a separate cached action on the matching native platform, rather than in the laptop client.

| Tool family           | Existing provisioner/pin                                                                                    | Remote bundle                                                                                                                                                                                      |
| --------------------- | ----------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Rust formatter        | `@rules_rust//tools/upstream_wrapper:rustfmt`, Rust 1.99.0 pin in `MODULE.bazel`                            | Native rustfmt, its required libraries/runfiles, and unchanged arguments/config. Resolve once outside execution, not through Bazel on the worker.                                                  |
| Bazel format/lint     | `@buildifier_prebuilt//:buildifier`, 7.3.1                                                                  | Exact platform binary and unchanged manifest transforms.                                                                                                                                           |
| Oxc                   | `src/external/declarative/node.rs`; `format/oxc.yaml` pins oxfmt 0.55.0; `lint/oxc.yaml` pins oxlint 1.70.0 | Existing SHA-pinned Node runtime plus an integrity-locked complete npm dependency tree, including the correct platform package and launcher. Run offline, without `npx` fetching during an action. |
| Repo-local executable | Existing `local_check` rule and generated provider                                                          | Executable plus its complete Bazel runfiles and declared source inputs; preserve passthrough JSON semantics.                                                                                       |

Reuse resolver and environment policy in `external/declarative/resolve.rs` and `external/environment.rs`. Add bundle resolution there rather than a second tool installer. npm version strings alone do not pin transitive/optional dependency bytes; commit the integrity closure used by both local and remote resolution before claiming parity. Never use an executor's PATH, npm cache, rustup installation, or Xcode selection to fill missing bundle inputs. If an override cannot be resolved to a verified bundle, report an operational error.

The action gets an isolated writable HOME/TMP, read-only source inputs, explicit locale/timezone matching current behavior, and a controlled tool PATH. Credentials and connection headers are client-only. The native action runs under the existing remote action sandbox; WASM also retains its existing capability filesystem. This preserves two separate properties: action isolation from the worker host and check isolation from unrelated source files.

`lint/rust`'s Bazel-aspect invocation is disabled in mono because CI already performs Clippy over dependents. Keep it disabled. In a repository enabling such a check, retain Bazel as the coordinator for that graph-aware invocation instead of nesting a Bazel server inside a REAPI check action. Its builds execute remotely through Bazel; this is an explicit orchestration exception, not automatic local check fallback. Remote qualification must inventory every enabled definition before rollout and reject other unsupported checks by name.

### Platforms and connection settings

Qualify the current native macOS ARM64 runner/tool bundles first. Linux artifacts must be built and tested natively on the available Linux architecture before routing checks there; a developer's host platform is not proof of the executor platform. The repository now contains Linux routing configuration, beyond the original “being enabled” description, but that is not evidence that every worker/tool bundle is usable. CI Linux switches only after live Linux qualification in the final acceptance task.

Send explicit `OSFamily=macos` or `OSFamily=linux` and the existing resource properties. `tools/remote-execution/nativelink/hub.json5` supplies macOS for missing OSFamily and matches OSFamily exactly; relying on the default would conceal routing bugs. OSFamily does **not** identify ISA or runtime compatibility. Until the pool advertises a matching architecture/runtime property, use the existing `worker-host` selector for an actually qualified native worker; do not add an unadvertised property and assume it constrains scheduling. Worker selection and artifact manifest must agree, and the worker must reject a bundle incompatible with its native architecture before loading code.

Resolve the same effective Bazel `build` configuration: ordered system/workspace/home rc files, imports, named/platform configs, instance name, and relevant explicitly configured build flags. Reuse CI's `.buildkite/steps/remote-execution.sh` endpoint selection rather than inventing another address. Endpoints remain machine/CI configuration, never literals in CHECKS.yaml. Carry cache and executor headers to their respective services, support the configured TLS path, and fail explicitly on an authentication mechanism the client cannot faithfully reproduce. Unsupported credential helpers are configuration errors, not permission to send anonymous requests or choose a different endpoint.

The checked-in NativeLink hub explicitly has no client authentication and relies on its reachable network boundary; existing macOS development configuration uses `grpc://` over that boundary. No new token is needed for that deployment. Do not generalize that observation to other endpoints. Remote headers, certificate paths, or helper output must never enter request metadata, action keys, logs, or source snapshots.

### CAS, action cache, and execution lifecycle

Use deterministic request serialization and canonical REAPI Directory/Command/Action messages. An action's input root includes the complete closure, request file, runner, components, and tools. Its command includes explicit arguments, environment, outputs, platform, and execution limits. Include the effective configuration, policy facts that affect execution, base/current content and metadata, package/check implementation, runner/ABI, platform, and tool identities. Do not add timestamps, random run IDs, local absolute workspace paths, or a head SHA unrelated to the observable inputs.

The client looks up the action result first, checks referenced output blobs, uploads only missing input blobs, then executes a miss. Use CAS batch operations within advertised limits and ByteStream for larger blobs. Verify sizes/digests on downloaded results. Missing evicted outputs are a miss, not a successful empty result. Execution/WaitExecution, retries, and server-reported missing inputs follow the [REAPI protocol](https://raw.githubusercontent.com/bazelbuild/remote-apis/main/build/bazel/remote/execution/v2/remote_execution.proto); reconnect to a known operation rather than blindly resubmitting it. Neither cache lookup nor storage is disabled for validation.

Ordinary findings, including failing findings, are valid completed work. The runner exits successfully after writing a complete typed result; the client maps findings to checkleft's existing exit status. Operational failures instead produce a non-successful action and are never accepted as a cacheable clean result. Preserve the distinction between a per-file tool error finding and a batch invocation failure. Do not manufacture successful ActionResults for transport failures, corrupt payloads, or timeouts.

Local source hashes and immutable bundle digests may be reused when their content identity is established. Always look up identical action keys normally; validate a miss using a genuinely changed input, not a cache-disable flag or artificial cache-key salt. Broad closures may invalidate more than ideal; that is a performance cost, not a reason to omit dependencies.

Maintain bounded concurrency and honor the existing host/check limits and cluster capacity. Preserve guest deadlines around guest work, not upload/queue time. Measure real connection, transfer, reconnect, and queue behavior before setting any new client admission or network deadline; document the observed peak, margin, and failure behavior. NativeLink may execute an action more than once, so runner actions must have no externally visible writes. Cancellation is best-effort if the server lacks CancelOperation; the client must still stop reporting a successful completed run and workers remain bounded by action limits.

### Remote unavailable

Recommend **no automatic local fallback once remote execution is selected**. An offline laptop, authentication error, missing native bundle, unavailable cluster, exhausted retry policy, or unsupported enabled check yields an explicit operational diagnostic and exit 1, using the existing generic execution-error convention. Exit 3 remains for undetermined changesets/GitHub input failures; findings-only failures remain exit 1. Partial completed results may be displayed, but never reported as an overall clean pass.

Automatic fallback offers offline convenience, but gives every concurrent agent permission to bring the expensive work back to the laptop during a common outage. The existing [remote-execution runbook](../../../remote-execution/README.md) records that Bazel fallback previously drove laptop load above 120. Checkleft's measured per-run CPU is smaller, but the correlated-failure mechanism is the same. A remote-only default exposes the outage and protects the goal of predictable laptop load.

Keep explicit local backend selection for standalone use, parity testing, and a developer deliberately choosing local work before the run; never switch backends in response to an error or a cache miss. Agent policy continues to prohibit automatic or improvised fallback. In mono CI, select the backend once with the existing CI routing decision and report which backend was selected; a remote-selected run does not silently switch mid-run. This changes availability policy for an opted-in remote run, not finding semantics on successfully executed inputs.

## Result fidelity and measured success

### Invariants and parity proof

The equivalence claim is about selected checks, findings, policy outcomes, exit status, and rendering semantics for the **same captured inputs, configuration, and native tool versions**. It is not equality of duration, completion order, host paths, or progress animation timing. Preserve human and JSON formats, locations, line/column conventions, PR-description surfaces, remediation strings, fixability, suggested edits, empty-scope handling, and deterministic final sorting. Translate only execution-root paths through the existing path/rendering conventions; never strip useful filenames or change remediation commands to remote-only paths.

Compare the actual public CLI using local and remote backends, including ordinary jj pre-push scope, Git working trees, uncommitted/new/deleted/renamed/binary files, CRLF, symlinks, unavailable PR text, unavailable base, hierarchical config, include/exclude policy, and exclusion audits. Include both passing and deliberately failing fixtures. Test dynamic `file/ifchange` discovery and `proto/breaking` base reads, plus whole-tree links and rustfmt module recursion. Tests must run through `bazel test` and the existing test sandbox.

Run a full repository parity sweep with `checkleft run --all` in the dedicated integrity path, because full-tree behavior is an explicit acceptance property. Preserve `whole_repo=true`, absent hunk/base data, the file-count check's full-tree no-op, and the actual changed-lines policy. Current code does not treat `--all` as a stricter ordinary run: checks requiring a base can intentionally no-op, while changed-lines filtering without hunks does not suppress all findings. Compare existing behavior rather than “fixing” it in the transport migration. Record every discrepancy and correct its cause, including any tests that encode a superseded assumption.

A hand-built RPC echo or fake executor can test framing but cannot prove integration. Before rollout, the real `bin/checkleft run` path must upload to the configured cluster, select a native worker, run the bundled tools in its sandbox, download findings, and return through normal rendering. Exercise a second identical run that is a cache hit; then genuinely change source, config, dependency, PR text, and tool identity in independent fixtures and prove the relevant cached result no longer applies. Test CAS eviction and stream interruption without disabling caches.

### Before/after acceptance

| Workload      | Observed warm local CPU reference | Remote local CPU | Status                  |
| ------------- | --------------------------------: | ---------------- | ----------------------- |
| Small Rust    |                       3.67–3.76 s | Not measured     | Requires implementation |
| Swift app     |                       3.80–4.49 s | Not measured     | Requires implementation |
| Documentation |                       4.84–4.94 s | Not measured     | Requires implementation |
| Large change  |                       8.67–9.24 s | Not measured     | Requires implementation |

The missing column cannot honestly be filled in a design-only change. Completion of the implementation requires an updated table with at least five sequential local/remote paired runs for each frozen workload, reporting first-use provisioning separately from steady-state execution and ordinary action-cache hits. Record local CPU, wall median/range, client snapshot/hash time, upload/download bytes, hit/miss evidence, queue time, worker execution, and actual platform/bundle digests. Include client descendants and separately account for any Bazel server work used to provision bundles; a warm dispatcher is not evidence that provisioning is free.

Require lower steady-state local CPU on every workload beyond the observed run-to-run variation, and at least a 50% reduction in the sum of the four median local CPU values. Also report wall-time differences; do not claim success by hiding a latency regression behind CPU savings. These are proposed acceptance criteria, not measured improvements. The current VCS/context CPU floor is roughly one CPU-second per run, so “zero laptop CPU” is not a credible target.

The final acceptance gate controls **default rollout**, not the earlier opt-in implementation. If a workload regresses materially or parity fails, keep the backend opt-in, fix the cause, and update this design and affected tests visibly before enabling it. The baseline study selected an architecture; this later study validates its actual integration and benefit. It must not be presented retrospectively as a comparison of two remote backends that were never both measured.

## Risks / open questions

- **Whole-tree transfer and hashing:** roughly 110 MB of tracked source in the measured docs snapshot can dominate a first upload. Conservative closure is deliberate for fidelity; narrowing requires evidence of equivalent reads, not merely matching the primary file list.
- **Direct-client maintenance:** reconnects, CAS eviction, auth, and capability negotiation are genuine new responsibility. Option 2 remains technically viable; the recommendation does not rest on an unmeasured assertion that Bazel is slow.
- **Native artifact compatibility:** the existing scheduler's OS property alone cannot prove architecture/Wasmtime compatibility. Native qualification and explicit worker selection are rollout prerequisites. Linux configuration checked into the repository does not establish live availability.
- **Declarative ambient reads:** existing tools run against a real checkout and can read configs or dependencies outside their argument list. The bundle/closure work must cover enabled mono checks before default rollout; silently converting those reads to “file missing” would break parity.
- **Operational errors and cache poisoning:** only a complete validated result can satisfy a gate. Failure findings remain cacheable data, while infrastructure failures must not become green cache entries. CAS trust stays within the same cluster trust boundary used by Bazel.
- **Unmeasured remote outcomes:** no latency, miss-rate, CPU-saving percentage, or offline experience is claimed as observed. Remote-only is the recommended policy for review; this document does not require an additional permission step before implementation is planned.

## Proposed implementation task breakdown

Breakdown size: 7 entries (7 in-scope, 0 deferred) — the work separates shared rc evaluation, REAPI transport, invocation capture/runner, native bundles, npm bundles, CLI routing, and the real-cluster parity/rollout sweep because each has a distinct exercised contract or provisioning boundary.

All estimates include tests, build plumbing, and documentation. Each is below 1,500 changed lines and 25 files, leaving margin below mono's enforced 30-file limit. Entries 1, 2, and 3 may start in parallel; entries 1 and 3 have incidental additions to `tools/checkleft/BUILD.bazel` that must be integrated. Native and npm provisioning are ordered because both substantially edit the bundle definition and resolution path; the later task must preserve and extend the earlier work. No implementation tasks are created by this document.

### Share effective Bazel rc evaluation

Move the generic ordered rc/import/config expansion out of the engine's endpoint detector into the existing shared Bazel-support source tree. Keep endpoint classification in the engine, preserve all current caller behavior, and expose an ordered option stream usable by checkleft without depending on engine types. This is an extraction with an exercised existing consumer, not a second rc parser.

**Major deliverables:**

1. Shared evaluation of import order, command inheritance, named/platform configs, empty overrides, and failure on unresolved configuration.
2. Engine endpoint detection consuming that implementation, with existing and added parity tests for headers and configuration precedence.

**Likely changed files:**

- `tools/checkleft/src/bazel_support.rs`
- `tools/checkleft/src/bazel_support/rc.rs` (new)
- `tools/checkleft/src/bazel_support/rc_tests.rs` (new)
- `tools/checkleft/BUILD.bazel`
- `lib/rust/bazel_support/BUILD.bazel`
- `tools/boss/engine/network-verification/src/detect.rs`

Estimated size: ~6 files / ~1100 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Add a conforming REAPI client

Add a small independently testable transport crate for the existing cluster, using generated pinned upstream protocol types and the workspace's tonic/prost toolchain. Its integration caller must perform a real content-addressed action round trip, including a second cache hit, so the crate lands with an exercised protocol rather than untested interface scaffolding. It accepts resolved connection settings and has no dependency on checkleft policy or the engine.

**Major deliverables:**

1. Capabilities, CAS/ByteStream upload/download, canonical digests, and action-cache lookup with missing-output recovery.
2. Execute/WaitExecution, typed failures, reconnect behavior, and credential-safe connection settings.
3. Bazel-run conformance tests plus a genuine cluster smoke caller recording cache-hit and native-worker evidence; measure before choosing new network limits.

**Likely changed files:**

- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel`
- `MODULE.bazel.lock`
- `tools/checkleft/remote-client/Cargo.toml` (new)
- `tools/checkleft/remote-client/BUILD.bazel` (new)
- `tools/checkleft/remote-client/src/lib.rs` (new)
- `tools/checkleft/remote-client/src/cas.rs` (new)
- `tools/checkleft/remote-client/src/execution.rs` (new)
- `tools/checkleft/remote-client/src/connection.rs` (new)
- `tools/checkleft/remote-client/tests/conformance.rs` (new)
- `tools/checkleft/remote-client/tests/cluster_smoke.rs` (new)
- `third_party/remote_apis/BUILD.bazel` (new)
- `third_party/remote_apis/extensions.bzl` (new)
- `tools/checkleft/remote-client/README.md` (new)

Estimated size: ~15 files / ~1450 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Capture and replay complete check invocations

Add frozen invocation requests and a native runner that reuses the current checker implementations. Exercise the adapter through an opt-in local snapshot execution path and end-to-end tests before adding network routing. Cover filesystem membership, descriptions, base files, discovery, and audit results together because they form the cacheable check invocation's semantic contract.

**Major deliverables:**

1. Versioned deterministic requests/results and a snapshot `SourceTree` retaining absence, type, base/current, and changeset semantics.
2. Native runner and local snapshot caller preserving configured grouping, dynamic required-file discovery, and exclusion audit behavior.
3. Meaningful round-trip tests for failing findings, rename/base reads, whole-tree reads, symlinks, and source mutation during capture.

**Likely changed files:**

- `tools/checkleft/src/action.rs` (new)
- `tools/checkleft/src/action/snapshot.rs` (new)
- `tools/checkleft/src/action/runner.rs` (new)
- `tools/checkleft/src/action/tests.rs` (new)
- `tools/checkleft/action_runner.rs` (new)
- `tools/checkleft/src/input.rs`
- `tools/checkleft/src/runner.rs`
- `tools/checkleft/src/exclusion.rs`
- `tools/checkleft/src/source_tree.rs`
- `tools/checkleft/src/external/runtime.rs`
- `tools/checkleft/src/main.rs`
- `tools/checkleft/src/lib.rs`
- `tools/checkleft/Cargo.toml`
- `tools/checkleft/BUILD.bazel`
- `tools/checkleft/tests/action_roundtrip_e2e.rs` (new)

Estimated size: ~15 files / ~1450 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Build native runner and Bazel tool bundles

Package the existing action runner, WASM descriptors/AOT artifacts, rustfmt, buildifier, and repo-local executable runfiles as digest-addressed native bundles. Extend existing Bazel packaging and resolvers, and test the same local snapshot caller with no ambient tools. Produce artifacts on the matching native platform, recording the platform and Wasmtime compatibility contract.

**Major deliverables:**

1. Bundle manifest and native build rules reusing `precompiled_cwasm_dir`, with verified runner/component/tool identities and metadata discovery.
2. Bundle resolution for Bazel-bound tools and complete runfiles, without nested Bazel invocations during a check action.
3. Native bundle qualification tests for relocation, missing tools, compatibility rejection, and absence of host PATH dependencies.

**Likely changed files:**

- `tools/checkleft/bazel/action_bundle.bzl` (new)
- `tools/checkleft/bazel/defs.bzl`
- `tools/checkleft/wasm/defs.bzl`
- `tools/checkleft/precompile_cwasm.rs`
- `tools/checkleft/BUILD.bazel`
- `tools/checkleft/src/action/bundle.rs` (new)
- `tools/checkleft/src/action.rs`
- `tools/checkleft/src/external/declarative/resolve.rs`
- `tools/checkleft/src/external/environment.rs`
- `tools/checkleft/tests/action_bundle_e2e.rs` (new)
- `tools/checkleft/docs/remote-execution.md` (new)

Estimated size: ~11 files / ~1100 changed lines

Effort hint: large

Dependencies: Capture and replay complete check invocations

Scope: in-scope

### Provision offline Oxc tool bundles

Extend the existing pinned Node/npm resolver to materialize complete integrity-locked oxfmt and oxlint trees into the bundle format. Use the same resolved tool versions locally and remotely, including platform-specific optional packages, so replacing `npx` download-at-execution does not also change formatter behavior. This follows native bundles because it extends their shared resolver and manifest.

**Major deliverables:**

1. Reviewed npm dependency integrity closure and platform-specific offline bundle preparation using the existing Node pin.
2. Local and snapshot-runner invocation through that bundle, retaining current transforms, arguments, and remediation text.
3. Tests covering markdown, nested config, JS/TS lint diagnostics, relocation, and operation without network or a pre-populated npm cache.

**Likely changed files:**

- `tools/checkleft/src/external/declarative/node.rs`
- `tools/checkleft/src/external/declarative/resolve.rs`
- `tools/checkleft/src/external/declarative/npm_bundle.rs` (new)
- `tools/checkleft/src/external/declarative/mod.rs`
- `tools/checkleft/src/external/declarative/tests_node.rs`
- `tools/checkleft/checks/format/oxc.yaml`
- `tools/checkleft/checks/lint/oxc.yaml`
- `tools/checkleft/tools/npm-bundles.lock.json` (new)
- `tools/checkleft/bazel/action_bundle.bzl`
- `tools/checkleft/BUILD.bazel`
- `tools/checkleft/tests/npm_bundle_e2e.rs` (new)
- `tools/checkleft/docs/remote-execution.md`

Estimated size: ~12 files / ~1100 changed lines

Effort hint: large

Dependencies: Build native runner and Bazel tool bundles

Scope: in-scope

### Route checkleft invocations through the remote backend

Connect the real CLI's scheduled requests to the REAPI client and native bundles, preserving the local policy/rendering boundary. Add explicit backend selection and the recommended remote-only error behavior, with no default rollout yet. Use shared rc evaluation and existing CI endpoint selection; remote discovery and audit work must not leave an unmeasured local WASM path.

**Major deliverables:**

1. Effective connection/platform configuration, remote discovery/dispatch, CAS sharing, cache-hit validation, and normal result aggregation in the real CLI.
2. Existing output and exit semantics for findings and operational failures, explicit local selection, cancellation, and no automatic fallback.
3. Integration tests through the actual CLI for cache invalidation, unavailable remote, unsupported checks/auth, malformed results, and partial failures.

**Likely changed files:**

- `tools/checkleft/src/remote.rs` (new)
- `tools/checkleft/src/remote/config.rs` (new)
- `tools/checkleft/src/remote/tests.rs` (new)
- `tools/checkleft/src/main.rs`
- `tools/checkleft/src/lib.rs`
- `tools/checkleft/src/runner.rs`
- `tools/checkleft/src/action.rs`
- `tools/checkleft/src/external/provider.rs`
- `tools/checkleft/src/external/runtime.rs`
- `tools/checkleft/Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock`
- `tools/checkleft/BUILD.bazel`
- `tools/checkleft/remote-client/BUILD.bazel`
- `tools/checkleft/tests/remote_execution_e2e.rs` (new)
- `.buildkite/steps/remote-execution.sh`
- `tools/checkleft/docs/remote-execution.md`

Estimated size: ~17 files / ~1450 changed lines

Effort hint: large

Dependencies: Share effective Bazel rc evaluation; Add a conforming REAPI client; Capture and replay complete check invocations; Build native runner and Bazel tool bundles; Provision offline Oxc tool bundles

Scope: in-scope

### Prove real-cluster parity and enable mono rollout

Run the genuine public CLI against the cluster on the frozen representative changes, the failing/edge-case corpus, and the dedicated full-tree integrity path. Qualify actual macOS and Linux native execution before their respective defaults change. This is an independently reviewable acceptance sweep and rollout, not a simulated transport test; populate the missing after measurements in the same PR that enables the qualified backend.

**Major deliverables:**

1. Exact findings/output/exit parity evidence for ordinary, CI, and `--all` behavior, including dynamic/base-file checks and supported enabled-definition inventory.
2. At least five paired measurements per workload, real hit/miss and routing evidence, transfer/queue breakdown, outage/reconnect evidence, and native bundle identities.
3. Default configuration and documentation changes only after those results satisfy acceptance; preserve local behavior for unconfigured repositories and report any unresolved gap instead of weakening the gate.

**Likely changed files:**

- `tools/checkleft/tests/remote_parity_e2e.rs` (new)
- `tools/checkleft/tests/remote_parity_corpus.rs` (new)
- `tools/checkleft/BUILD.bazel`
- `CHECKS.yaml`
- `.buildkite/steps/remote-execution.sh`
- `.buildkite/steps/checks.sh`
- `.buildkite/steps/integrity-checkleft.sh`
- `tools/checkleft/docs/remote-execution.md`
- `tools/checkleft/docs/designs/checkleft-run-checks-on-remote-executors.md`

Estimated size: ~9 files / ~900 changed lines

Effort hint: large

Dependencies: Route checkleft invocations through the remote backend

Scope: in-scope
