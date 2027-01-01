//! Shared log-file path resolution + rotation handling for Boss.
//!
//! This crate is the **single source of truth** for everything both the
//! engine and `bossctl` need to know about Boss's on-disk logs:
//!
//! - **Path resolution** ([`paths`]): which file backs each [`LogSource`]
//!   under a state root, plus the `BOSS_ENGINE_AUDIT_PATH` override and the
//!   default `~/Library/Application Support/Boss` state root. Multi-file
//!   sources (rotated segments, day-dated diagnostics) are enumerated via
//!   [`resolve_log_source_files`].
//! - **Rotated-segment naming + ordering** ([`segments`]): the
//!   `<base>.<unix_seconds>` filename scheme introduced in PR #1081, the
//!   enumeration of those segments alongside a live file, and their
//!   chronological (ascending-timestamp) ordering.
//! - **Line/grep reading** ([`reader`]): missing-file-tolerant readers used
//!   to tail and follow the rotated logs.
//! - **Structured query** ([`query`]): time-window selection, field-aware
//!   filters (target / level / key=value), capped tails, and explicit
//!   truncation reporting — so a truncated result is never silent.
//!
//! - **Day-rotated background writer** ([`day_rotated_log`]): non-blocking
//!   UTC-day-rotated JSONL writer shared by `ipc_log` and `population_timing`.
//! - **Serialized JSONL append** ([`jsonl_append`]): process-wide mutex-guarded
//!   single-`write_all` JSONL appender.
//! - **Size-based rotation** ([`rotating_file`], [`trace_rotation`]): bounded
//!   size-rotated writers and retention pruning for engine text and trace logs.
//!
//! Before this crate existed, the format lived in two places that had to be
//! kept in lockstep by hand: the engine writer/pruner in
//! [`trace_rotation`] (which *creates* `<base>.<unix_seconds>`
//! files) and the `bossctl` reader added in PR #1197 (which *consumes* them).
//! They had already drifted on the sort key — the writer sorted segment
//! filenames lexicographically (correct only because the suffix is a
//! fixed-width 10-digit timestamp) while the reader parsed the suffix as a
//! `u64`. Both call sites now route through [`segments`], which sorts
//! numerically, so a single definition governs the format.
//!
//! ## On-disk format is load-bearing
//!
//! Deployed engines have already written rotated files using the
//! `<base>.<unix_seconds>` scheme; existing logs depend on it. The naming in
//! [`segments::rotated_segment_path`] reproduces that exact format. Do not
//! change it without a migration for files already on disk.

pub mod day_rotated_log;
pub mod jsonl_append;
mod paths;
mod query;
mod reader;
pub mod rotating_file;
mod segments;
pub mod trace_rotation;

pub use paths::{
    APP_POPULATION_TIMING_PREFIX, AUDIT_PATH_ENV, CONTROL_TOKEN_FILENAME, DIAGNOSTICS_DIR, DISPATCH_EVENTS_DIR,
    DISPATCH_EVENTS_LIVE_FILENAME, ENGINE_AUDIT_FILENAME, ENGINE_PID_FILENAME, ENGINE_TEXT_LOG_FILENAME,
    ENGINE_TRACE_FILENAME, EVENTS_SOCKET_FILENAME, FRONTEND_SOCKET_FILENAME, LogSource, POPULATION_TIMING_PREFIX,
    SPAWN_DIAGNOSTICS_PREFIX, STATE_DB_FILENAME, STATE_ROOT_SUFFIX, TMUX_SOCKET_FILENAME, UI_STALLS_PREFIX,
    audit_path_override, day_rotated_files, default_audit_log_path, default_control_token_path,
    default_engine_pid_path, default_engine_text_log_path, default_events_socket_path, default_frontend_socket_path,
    default_state_db_path, default_state_root, default_tmux_socket_path, is_production_shaped, is_test_process,
    merge_day_rotated_files, resolve_log_source_files, resolve_log_source_path,
};
pub use query::{
    LogFilter, QueryResult, follow_line_matches, line_matches, now_epoch_ms, parse_time_spec, query_log_files,
    record_timestamp_ms, truncation_notice,
};
pub use reader::{collect_tail_lines, read_file_lines, read_new_content, read_new_content_filtered};
pub use segments::{
    is_rotated_segment_of, next_rotated_path, next_rotated_path_from, now_unix_secs, rotated_segment_path,
    rotated_segments, segments_with_live,
};
