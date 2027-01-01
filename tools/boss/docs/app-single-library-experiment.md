# App single-library experiment

Verdict: unproven — app-edit median worker execution fell 21.087 s (3.89%) and elapsed fell 102.891 s (27.23%); shared-edit median worker execution fell 138.371 s (13.35%) and elapsed fell 252.463 s (40.21%), but elapsed regressions in three of six matched pairs prevent claiming a repeatable speedup or no elapsed penalty.

The elapsed-time criterion is not met. The PR is ready for review through the engine's normal publication path; that state is not evidence that the performance criterion was met, and merging this conversion requires an explicit repo owner decision. Three repetitions of each of two real source edits produced twelve measured builds on one frozen base and the same remote worker pool. App library/metadata/Clippy execution fell in all six matched pairs: its median fell 105.275 s (54.53%) for app edits and 103.246 s (33.63%) for shared edits. Total worker execution fell in five pairs. The broad queue variation makes the attractive elapsed-time medians insufficient evidence of a production latency improvement. A subsequent equivalent CI cohort on the same worker class and source-edit cases can assess the elapsed criterion; no CI speedup is asserted here.

For every app-edit pair, the affected Rust/metadata/Clippy action count fell from 38 to 35. The only removed actions were the `app:app_test_support` library, metadata, and Clippy actions. For shared edits, the count fell from 68 to 67: removing those same three actions adds two small `app-test-fakes:legacy_service_fakes` compilation actions to preserve the in-crate unit-test graph. The tables report measured execution costs, including those helper costs.

This is the app-only conversion because combining app and runtime exceeds the 40-file scope cutoff. Runtime consolidation remains a separate capability with its own helper isolation and measurements. The current implementation and evidence span 50 files.

## Results

All twelve measured commands exited 0. Times below are seconds.

| Edit   | Metric                         | Baseline median | Candidate median |              Change |
| ------ | ------------------------------ | --------------: | ---------------: | ------------------: |
| app    | Bazel elapsed                  |         377.820 |          274.929 |  -102.891 (-27.23%) |
| app    | Critical path                  |         377.150 |          274.290 |  -102.860 (-27.27%) |
| app    | Worker execution               |         542.042 |          520.955 |    -21.087 (-3.89%) |
| app    | Summed queue                   |        2323.772 |          745.766 | -1578.006 (-67.91%) |
| app    | App library + Clippy execution |         193.069 |           87.794 |  -105.275 (-54.53%) |
| shared | Bazel elapsed                  |         627.928 |          375.465 |  -252.463 (-40.21%) |
| shared | Critical path                  |         627.210 |          374.860 |  -252.350 (-40.23%) |
| shared | Worker execution               |        1036.730 |          898.359 |  -138.371 (-13.35%) |
| shared | Summed queue                   |        2138.850 |          527.029 | -1611.821 (-75.36%) |
| shared | App library + Clippy execution |         307.022 |          203.776 |  -103.246 (-33.63%) |

### Every measured build

| Sample        | Rust/metadata/Clippy actions |  Elapsed | Critical path | Worker execution | Summed queue | App library + Clippy |
| ------------- | ---------------------------: | -------: | ------------: | ---------------: | -----------: | -------------------: |
| app-base-1    |                           38 |  474.496 |       473.480 |          455.938 |     2921.911 |              193.069 |
| app-head-1    |                           35 |  510.130 |       509.340 |          594.692 |     3028.692 |               87.794 |
| app-base-2    |                           38 |  139.817 |       139.030 |          547.502 |        0.433 |              224.785 |
| app-head-2    |                           35 |  274.929 |       274.290 |          520.955 |      745.766 |              146.297 |
| app-base-3    |                           38 |  377.820 |       377.150 |          542.042 |     2323.772 |              174.754 |
| app-head-3    |                           35 |   75.361 |        72.870 |          411.896 |        0.575 |               87.410 |
| shared-base-1 |                           68 | 1651.417 |      1650.690 |          963.344 |    14059.613 |              324.314 |
| shared-head-1 |                           67 |  270.504 |       269.960 |          898.359 |       41.508 |              203.776 |
| shared-base-2 |                           68 |  273.793 |       273.270 |         1044.780 |      653.242 |              307.022 |
| shared-head-2 |                           67 |  714.076 |       712.350 |          798.636 |     3922.926 |              152.076 |
| shared-base-3 |                           68 |  627.928 |       627.210 |         1036.730 |     2138.850 |              299.328 |
| shared-head-3 |                           67 |  375.465 |       374.860 |         1013.900 |      527.029 |              246.565 |

### Paired changes

| Edit/pair | Elapsed change | Worker-execution change | App library + Clippy change |
| --------- | -------------: | ----------------------: | --------------------------: |
| app/1     |        +35.634 |                +138.754 |                    -105.275 |
| app/2     |       +135.112 |                 -26.547 |                     -78.488 |
| app/3     |       -302.459 |                -130.146 |                     -87.344 |
| shared/1  |      -1380.913 |                 -64.985 |                    -120.538 |
| shared/2  |       +440.283 |                -246.144 |                    -154.946 |
| shared/3  |       -252.463 |                 -22.830 |                     -52.763 |

### Invocation records

| Sample        | Bazel invocation                       |
| ------------- | -------------------------------------- |
| app-base-1    | `f5cbab0d-2730-42b4-b4ee-ec8160196282` |
| app-base-2    | `96725eba-d117-4725-898f-c5c3e0452015` |
| app-base-3    | `179a02ac-57fb-4fb3-9542-014ccfa1da20` |
| app-head-1    | `9a05e498-7843-45e6-8db0-4673bde1bcb5` |
| app-head-2    | `122c94e3-c5a4-4245-920d-be3a03bfcc37` |
| app-head-3    | `7a16066e-490d-410f-a78c-50cc5486a37e` |
| shared-base-1 | `a6d68f3f-b8bc-4e88-9b4d-c9e61294ff8e` |
| shared-base-2 | `761970a9-74d8-4319-83c4-d54ad278cd33` |
| shared-base-3 | `6e5ed854-4eef-4b55-95e6-284c7dbf0afa` |
| shared-head-1 | `f0cb389f-64ff-4cd9-b0d0-563c40532bc0` |
| shared-head-2 | `9971c3bb-a11d-45c1-9646-98e6264786f6` |
| shared-head-3 | `1800c0fb-82ba-44c4-b281-5c58ec72ffd5` |

Cached Rust/metadata/Clippy spawns in these affected-action logs: 0. Unchanged actions continue to use the action, disk, and remote caches.

## Remaining variant opportunities

Ranked by median executed Rust, metadata, and Clippy seconds across the three candidate shared-edit runs. These are gross per-edit work opportunities before replacement-helper costs, not measured elapsed-time savings or a ranking of variants untouched by this edit.

| Variant                                                                    | Median worker-seconds | Samples                |
| -------------------------------------------------------------------------- | --------------------: | ---------------------- |
| `//tools/boss/engine/core:runtime_test_support`                            |                59.137 | 59.137, 71.501, 54.643 |
| `//tools/boss/engine/completion:completion_test_support`                   |                32.094 | 25.487, 34.923, 32.094 |
| `//tools/boss/engine/live-status-runtime:live_status_runtime_test_support` |                 5.581 | 8.384, 5.581, 3.275    |
| `//tools/boss/engine/live-worker-state:live_worker_state_test_support`     |                 4.740 | 4.740, 7.152, 3.514    |

## Measurement method

Both trees use base `1fbbab1b8f66a08c947679cd70b3b07384abbd74`; the measured conversion snapshot is `7fb65849477ceebe7ba015bb97512b066fdd8c90`. Other changes landing on the default branch are excluded from this comparison. The measurements use one workspace/client and the same configured Darwin arm64 remote-execution pool, Bazel 9.3.3, fastbuild, the inherited `agent` configuration (`ci-strip` and pipelined Rust compilation), and the repository's `remote_download_outputs=minimal` default.

Each sample first restores its recorded tree and warms the same target set. It then applies a small, behavior-preserving source edit and repeats the build with separate profile and execution-log paths. Warm-up results are excluded from the measurement tables. Action, disk, and remote caches remain enabled throughout. No cache flags, build priorities, or artificial load are changed.

The edit cases are:

- **App edit:** rename the local `registry` identifier within `app/src/metrics_init.rs::init_all` to `startup_registry_sample_1`, `_2`, or `_3`.
- **Shared edit:** rename the local `guard` identifier within `live-worker-state/src/lib.rs::is_run_live` to `live_states_sample_1`, `_2`, or `_3`.

The same numbered rename is applied to both trees in each pair. The shared file differs between the two trees, so the paired source actions have their own inputs. The order is `base1, head1, head2, base2, base3, head3` for app edits, followed by `head1, base1, base2, head2, head3, base3` for shared edits. The temporary edits are restored before publication.

Every warm-up and measured build uses this target set and options; only the output paths change:

```sh
bazel build //tools/boss/engine/app:all \
  //tools/boss/engine/service-fixture-adapters:all \
  //tools/boss/engine/completion-service-fixtures:all \
  --show_progress --show_progress_rate_limit=30 \
  --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect \
  --output_groups=+clippy_checks \
  --profile="$RESULTS/app-base-1.profile.gz" \
  --execution_log_json_file="$RESULTS/app-base-1.execution.json"
```

`RESULTS` is an absolute output directory. The command builds the app libraries, unit/external test binaries, and fixture targets, including Clippy. Behavior-test execution is recorded separately.

Elapsed time and critical path come from Bazel's completed-command summary. Worker-seconds sum `executionWallTime` for executed actions; queue-seconds sum `queueTime`. Cached spawns are excluded using the existing `tools/rustc-profile/action_times.py` reader. Rust library, metadata, and Clippy work is identified by the `Rustc`, `RustcMetadata`, and `Clippy` mnemonics. Summed parallel queue or worker time can exceed elapsed time. Unchanged actions still reuse caches; zero cached compilation spawns in an affected sample does not mean the whole graph was uncached.

The shared workers are not pinned or isolated. Queue delay, worker contention, and output handling therefore vary between runs. These current macOS measurements are kept separate from the older Linux CI cohort and the intervening optimizations described in [the app compile-cost investigation](investigations/engine-app-compile-cost-2026-12-28.md).

## Variant audit and resulting graph

The baseline is `1fbbab1b8f66a08c947679cd70b3b07384abbd74`. Earlier fixture extractions and guarded app access are already present on that base. This conversion follows the test-only alias approach in [the work-db experiment](work-db-single-library-experiment.md) and [mono#5350](https://github.com/spinyfin/mono/pull/5350).

Before this change, `app:app_test_support` compiled `app/src/lib.rs` again with `test-support`, substituted service dependencies, and `core:runtime_test_support`. No app source feature gates remained: the significant difference was the runtime/service type identities and feature propagation. Its direct consumers were `app-fixtures` and `phone_merge_test`. Through the facade, the external suites were `board_dispatch`, `coordinator_conversation`, `frontend_session`, `policy_rpc`, `probe_progress`, `proposal_lifecycle`, `proposal_questions`, `review_service_rpc`, and `worker_pane_lifecycle`.

`app_test_support` is now a narrowly visible `testonly` alias of `app`. All ten external suites use the production app and service identities. `app-fixtures`, `service-fixture-adapters`, and `completion-service-fixtures` own the small compatibility surfaces and shared recipes. The production app keeps its existing `APP_DEPS`. `ServerState` remains private. The in-crate `app_test` binary still compiles under `cfg(test)`; its small `app-test-fakes:legacy_service_fakes` specialization preserves the old unit-test dependency identities. This removes a duplicate library build, not the necessary unit-test binary build.

`core:runtime_test_support` remains a second compile of `core/src/lib.rs`, with a separate crate name, `test-support`, `CORE_TEST_SWAPS`, and `tempfile`. Its extra surface includes fixture construction, conflict injection, audit locking, board observations, hook envelopes, and recapture helpers. On the baseline, direct consumers included the fixture app library, `app_test`, all ten external app suites, `app-fixtures`, `engine-test-support`, the eight core suites (`completion_merge`, `conflict_reconciliation`, `coordinator_admission`, `coordinator_launch`, `coordinator_recovery`, `run_cost_persistence`, `storage_lifecycle`, `storage_review`), and `spoke-adapter:integration_test`.

After conversion, the external app suites use production runtime types through `service-fixture-adapters`. The runtime variant remains for the in-crate app test, core suites, `engine-test-support`, and spoke integration. Neutral helper re-exports from `engine-test-support` also retain a transitive runtime-variant dependency. Runtime consolidation is the separately recorded remainder of the app-only conversion; no other large library variant is consolidated here.

## Public fixture operations and access enforcement

The app's opaque `test_api` and guarded service-control handles were established before this conversion. The additional operations below must cross crate boundaries to let the existing tests inspect or control the same production objects. They are hidden fixture operations; their implementations retain the existing behavior.

| Provider                           | Newly reachable operation or value                                                                                                                                                            |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Runtime audit                      | `__fixture_lock_audit_globals_for_tests`                                                                                                                                                      |
| Runtime board invalidation metrics | `__fixture_pushes`, `__fixture_full_assemblies`, `__fixture_runtime_patches`                                                                                                                  |
| Frontend metrics                   | `__fixture_test_registry`                                                                                                                                                                     |
| Session queue                      | `__fixture_next`, `__fixture_backdate_oldest_bulk_entry`                                                                                                                                      |
| Runtime run-cost capture           | `__fixture_drain_delayed_recapture`                                                                                                                                                           |
| Dispatch coordinator               | `__fixture_inflight_dispatches`, `__fixture_recover_execution_bookmark_for_test`                                                                                                              |
| Execution worker pool              | `__fixture_idle_count`, including idle overflow slots, `__fixture_claim_working`                                                                                                              |
| Live-worker registry               | `__fixture_set_persist_boundary`, `__fixture_update_shell_pid`                                                                                                                                |
| Completion handler                 | `__fixture_with_collaborators`, `__fixture_with_publisher`                                                                                                                                    |
| Completion source collector        | `__fixture_fixture`                                                                                                                                                                           |
| Completion guide-wait observations | `__fixture_set_review_guide_wait_clock`, `__fixture_enable_review_guide_wait_observations`, `__fixture_review_guide_wait_observations`, and the hidden `ReviewGuideWaitObservation` re-export |

The convenience APIs live in `testonly` crates with package-specific Bazel visibility. Ordinary shipped targets cannot depend on them. The existing fixture boundary test now recognizes every `__fixture_*` identifier and scans the production dependency sources using the existing `attention_sources` collector. It rejects shipped references to the guarded operations and app fixture handles, including calls, imports, aliases, and re-exports outside the approved fixture implementation and test contexts. Provider allowances cover accessor definitions and bodies; ordinary functions in the same provider files are still checked. Regression cases exercise that distinction and retain the marker-based declaration rules from the prerequisite.

This is enforcement by the Bazel graph and repository boundary test. Rust visibility alone does not restrict the hidden cross-crate methods to tests. The diagnostic record is public to describe the guarded observation accessor’s return value; the record itself exposes no mutation or fixture setup. No private server fields are exposed. Default control state preserves production behavior; fixture clocks, observation buffers, and the once-only persistence signal remain unset until explicitly supplied by a fixture.

Existing shared recipes supply completion harnesses, successful cube/runner doubles, merge-poller helpers, and parameterized execution-contract stubs. Compatibility wrappers preserve queue delivery acknowledgements, hook-envelope types, idle overflow accounting, recapture drainage, and dispatch fault semantics. Board invalidation metric readers, frontend registry construction, session queue drain/backdate operations, and worker-pool claim/idle helpers have one implementation in their owning crates; the service-fixture adapters call those always-compiled `__fixture_*` definitions rather than keeping parallel bodies. No production source is copied or compiled through cross-package source labels. No existing test assertion or native shard count is removed.

## Local validation

- All twelve measured `bazel build` invocations in the table exited 0 with the Rust Clippy aspect enabled. Their identical target set includes the app library, the in-crate test binary, all ten external app behavior suites, and the two fixture packages. Each preceding warm-up also exited 0; warm-ups are excluded from the statistics.
- `bazel test //tools/boss/engine/app:fixture_boundaries_test //tools/boss/engine/app:production_fixture_controls_test //tools/boss/engine/service-fixture-adapters:all //tools/boss/engine/completion-service-fixtures:all --show_progress --show_progress_rate_limit=30` exited 0 with all five test targets passing, using cached results after their individual development runs. Invocation: `55007d8c-c5cf-4322-a89c-f28a3369a0fd`. Coverage includes production fixture controls, idle overflow counting, deterministic recapture drainage, and rejection of fixture access from ordinary production functions.
- The boundary scanner's broadened identifier matching initially rejected authorized declarations. Preserving its existing marker-authorized declaration handling fixed that regression; the focused boundary test then exited 0 (`89f08fee-bb1e-4687-97af-44d6eea8c757`) before the combined run above. No assertion or check was weakened.
- The hermetic Cargo workspace update and `bazel mod deps --lockfile_mode=update` both exited 0. `MODULE.bazel.lock` remained unchanged.
- After the final measurement, the restored source tree had an empty diff against the recorded conversion snapshot. Neither source-edit sample identifier remained in the two edited functions.

No test assertions, fixture fault points, test targets, or native shard counts were removed. The measured build commands compile tests; they do not claim that every behavior suite was executed locally.
