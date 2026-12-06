// Recorded Buildkite excerpts; terminal escapes and successful-test output removed.
// Compile: https://buildkite.com/flunge/mono/builds/32706
// Test and ENOSPC: https://buildkite.com/flunge/mono/builds/32710
pub const COMPILE: &str = r###"ERROR: /var/lib/buildkite-agent/builds/zoologist-1/flunge/mono/tools/boss/engine/work-db/BUILD.bazel:122:10: Running Clippy on //tools/boss/engine/work-db:work_db_test failed: (Exit 1): process_wrapper failed: error executing Clippy command (from aspects [@@rules_rs++rules_rust+rules_rust//rust/private:clippy.bzl%rust_clippy_aspect] on rust_test rule target //tools/boss/engine/work-db:work_db_test) 
error[E0308]: mismatched types
   --> tools/boss/engine/work-db/src/gatekeeper_resolution.rs:501:31
    |
501 |         let db = WorkDb::open(&path).unwrap();
    |                  ------------ ^^^^^ expected `PathBuf`, found `&PathBuf`
    |                  |
    |                  arguments to this function are incorrect
    |
note: associated function defined here
   --> tools/boss/engine/work-db/src/create_entities.rs:55:12
    |
 55 |     pub fn open(path: PathBuf) -> Result<Self> {
    |            ^^^^ -------------
help: consider removing the borrow
    |
501 -         let db = WorkDb::open(&path).unwrap();
501 +         let db = WorkDb::open(path).unwrap();
"###;

pub const TEST: &str = r###"==================== Test output for //tools/boss/engine/app:app_test (shard 6 of 8):
test app::tests::worker_readoption::a_hook_callback_run_reports_that_there_was_no_tail_to_restore ... ok
test app::tests::worker_readoption::answer_agent_orphaned_execution_with_resolved_comment_is_reaped ... ok
test app::tests::worker_probe_dispatch::probe_defers_through_fanout_then_delivers_on_stop ... ok
test app::tmux_health::tests::unsupported_parseable_tmux_keeps_the_health_notice ... ok
test app::tests::worker_tier::peer_not_descending_from_a_worker_is_unclassified ... ok
test app::worker_events::editorial_gate_tests::flag_on_non_editorial_command_is_skipped ... ok
test metrics_init::tests::init_all_registers_all_declared_counters ... ok
test app::tests::worker_tier::critical_confirmation_authenticates_socket_peer_even_with_worker_gate_disabled ... ok
test app::tests::worker_probe_dispatch::dispatch_probe_reply_emits_probe_replied_after_followup_stop ... ok
test app::tests::worker_tier::work_tree_response_filters_private_drafts_only_for_workers ... ok
test app::tests::worker_readoption::readoption_registers_the_durable_tmux_session_name ... ok
test app::tests::worker_pane_reattach::execution_read_failure_schedules_a_retry ... ok
test app::work_tree_loads::tests::committed_write_before_publication_cannot_join_the_old_tree ... ok
test app::tests::worker_process_reaping::reap_worker_process_tree_kills_orphan_child ... ok
test app::tests::work_tree_delta::slow_board_read_does_not_block_a_different_product_on_the_same_session ... ok
test app::tests::proposals::multiple_choice::structured_dispositions_chosen_by_a_non_owner_resume_the_worker_instead_of_acting ... ok
test app::tests::tmux_teardown::grok_failed_ingest_usage_unavailable_write_does_not_hold_back_kill ... ok
test app::tests::proposals::chore_questions::invariant::blocked_question_always_has_an_answerable_surface::revision ... ok
failures:
---- app::tests::proposals::answer_latency::an_answer_that_launches_work_is_not_queued_behind_a_slow_cube_lease stdout ----
answer latency during a held cube lease: 368.560166ms (launch still pending: true)
thread 'app::tests::proposals::answer_latency::an_answer_that_launches_work_is_not_queued_behind_a_slow_cube_lease' (131189164) panicked at tools/boss/engine/app/src/app/tests/proposals/answer_latency.rs:281:5:
an answer must be recorded and replied to within 300ms while the launch is still waiting for a cube lease; it took 368.560166ms
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
failures:
    app::tests::proposals::answer_latency::an_answer_that_launches_work_is_not_queued_behind_a_slow_cube_lease
test result: FAILED. 212 passed; 1 failed; 0 ignored; 0 measured; 1489 filtered out; finished in 10.28s
================================================================================
//tools/boss/engine/app:app_test                                          FLAKY, failed in 1 out of 9 in 64.8s
"###;

pub const DISK_FULL: &str = r###"INFO: From Compiling Rust bin //tools/boss/engine/spoke-journal:spoke-journal_test (Rustc):
warning: stripping debug info with `rust-objcopy` failed: exit status: 1
  |
  = note: LLVM ERROR: IO failure on output stream: No space left on device
          
warning: 1 warning emitted
"###;
