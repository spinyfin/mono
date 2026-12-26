//! CLI command implementations for `cube`.
//!
//! This module is a thin shim: it wires up the per-area submodules and
//! re-exports the crate's public surface (`run`, `RunResult`, `CubeError`).
//! All logic lives in the submodules, grouped by the area of the CLI they
//! serve.

mod bazel_output_base;
mod change;
mod checkleft_gate;
mod cleanup;
mod disk;
mod dispatch;
mod display;
mod errors;
mod excludes;
mod fetch_coalesce;
mod fix_history;
mod fs_util;
mod gc;
mod gh_pr;
mod git_transport_lock;
mod health;
mod idle_catchup;
mod jj;
mod jj_registrations;
mod lease_reclaim;
mod lease_scan;
mod orphan_bazel_bases;
mod periodic_cleanup;
mod pr;
mod pr_body;
mod pr_confirm;
mod pr_head;
mod process_guard;
mod provision;
mod reclaim;
mod reconcile;
mod registration;
mod release_bookmark_gc;
mod repo;
mod repo_reclone;
mod repo_source;
mod reset;
mod resolution_build_gate;
mod rewrite_scratch;
mod salvage;
mod squash_bookmark_gc;
mod stage;
pub(crate) mod store_gc;
pub(crate) mod store_gc_index;
mod store_gc_integrity;
pub(crate) mod store_gc_quiet;
mod stuck_prune;
mod util;
mod workspace;
mod workspace_local_rebase;
mod workspace_ops;
pub(crate) mod workspace_status;

#[cfg(test)]
mod test_fs;
#[cfg(test)]
pub(crate) mod tests;

pub use dispatch::run;
pub use errors::{CubeError, RunResult};
