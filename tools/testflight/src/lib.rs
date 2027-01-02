//! App Store Connect upload, validation, and TestFlight release notes.
//!
//! Product-specific values (bundle IDs, path globs, empty-notes copy, skip
//! rules, tags, build numbers, signing) stay with the caller. Credentials
//! come from the `APP_STORE_CONNECT_*` environment variables.

mod altool;
mod asc;
mod credentials;
mod notes;
mod runner;

#[cfg(test)]
mod altool_tests;
#[cfg(test)]
mod asc_tests;
#[cfg(test)]
mod fake_runner;
#[cfg(test)]
mod notes_tests;

pub use altool::upload_ipa;
pub use asc::{APP_STORE_CONNECT_API, DEFAULT_JWT_REFRESH_AFTER, FinishRequest, finish};
pub use credentials::AppStoreConnectCredentials;
pub use notes::{NotesRequest, generate_notes};
pub use runner::{Command, CommandOutput, CommandRunner, ProcessCommandRunner, RunnerError};

pub use altool::UploadRequest;

/// Mint an App Store Connect bearer JWT via `xcrun altool --generate-jwt`.
///
/// The private key is staged into a temporary `0700` directory and cleaned up
/// before returning; raw `altool` output is never included in errors.
pub fn mint_jwt<R: CommandRunner>(runner: &R, credentials: &AppStoreConnectCredentials) -> anyhow::Result<String> {
    let (_key_dir, key_file) = altool::stage_private_key(credentials)?;
    altool::generate_jwt(runner, credentials, &key_file)
}

mod secret_file;
