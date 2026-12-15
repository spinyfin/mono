//! Credentials shared by release asset uploads and verification downloads.

use std::time::Duration;

use crate::{Command, CommandRunner};

pub(crate) fn resolve_github_token(runner: &impl CommandRunner) -> Option<String> {
    for var in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(token) = std::env::var(var) {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    let output = runner
        .run_with_timeout(&Command::new("gh", ["auth", "token"]), Duration::from_secs(15))
        .ok()?;
    if output.success {
        let trimmed = output.stdout.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}
