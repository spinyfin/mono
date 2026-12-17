//! Shared, deterministic primitives for repository release workflows.
//!
//! The deterministic resolver is kept separate from command orchestration so
//! release decisions can be tested with captured command output rather than a
//! network connection or a checkout with remote credentials.

pub mod commands;
mod github_auth;
pub mod github_mirror;
mod http_runtime;
pub mod http_upload;
pub mod r2;

mod asset_check;
mod config;
mod decision;
mod draft_claim;
mod draft_recovery;
#[cfg(test)]
mod fake_github;
#[cfg(test)]
mod r2_prepare_tests;
mod release_api;
mod release_state;
mod runner;
mod version;

pub use config::{NotesConfig, NotesSource, RecoveryConfig, ReleaseConfig, VersionConfig, VersionScheme};
pub use decision::{SkipDecision, SkipInput, SkipReason, Trigger, assert_allowed_trigger, should_skip, skip_log_line};
pub use release_state::{
    GitHubRelease, LastReleases, ReleaseState, ReleasedVersion, query_release_state, resolve_last_release,
    resolve_last_released,
};
pub use runner::{
    Command, CommandOutput, CommandRunner, ProcessCommandRunner, RunnerError, STALL_TIMEOUT, retry_command,
    retry_command_with_stall,
};
pub use version::{NextVersion, compute_next_version};

use thiserror::Error;

/// Errors returned by config parsing, version resolution, and release queries.
#[derive(Debug, Error)]
pub enum ReleaseError {
    #[error("invalid release configuration: {0}")]
    InvalidConfig(String),

    #[error("invalid TOML: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("invalid GitHub releases response: {0}")]
    Json(#[from] serde_json::Error),

    #[error("failed to list releases after {attempts} attempts: {last_error}")]
    ReleaseListUnavailable { attempts: usize, last_error: String },

    #[error("failed to query remote tags: {0}")]
    RemoteTagsUnavailable(String),

    #[error(
        "release API snapshot is incomplete: it reports {api_tag:?} as the highest matching release, but git ls-remote reports {remote_tag}"
    )]
    ReleaseListUnderreported {
        api_tag: Option<String>,
        remote_tag: String,
    },

    #[error("remote tag {tag} has no matching GitHub release")]
    LeakedRemoteTag { tag: String },

    #[error("could not determine whether remote tag {tag} has a GitHub release: {detail}")]
    ReleaseTagLookupUnavailable { tag: String, detail: String },

    #[error("unsupported trigger source {trigger_source:?}; expected schedule, ui, or api")]
    UnsupportedTrigger { trigger_source: String },
}

/// Convenient result alias for this crate.
pub type Result<T> = std::result::Result<T, ReleaseError>;
