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
pub use asc::finish;
pub use credentials::AppStoreConnectCredentials;
pub use notes::{NotesRequest, generate_notes};
pub use runner::{Command, CommandOutput, CommandRunner, ProcessCommandRunner, RunnerError};

pub use altool::UploadRequest;
pub use asc::FinishRequest;

mod secret_file;
