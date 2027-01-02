//! Failed-command evidence retained by terminal blocked declarations.

use serde::{Deserialize, Serialize};

/// Exact failed command preventing a terminal run from producing required evidence.
/// Carried beside the run-done payload, like its progression criterion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockedCommandEvidence {
    pub command: String,
    pub exit_code: i32,
    pub output: String,
}

impl BlockedCommandEvidence {
    pub fn validate(&self) -> Result<(), String> {
        if self.command.trim().is_empty() || self.output.trim().is_empty() || self.exit_code == 0 {
            return Err(
                "blocked command evidence requires the exact failed command, nonzero exit_code and error output".into(),
            );
        }
        Ok(())
    }

    pub fn detail(&self) -> String {
        format!(
            "Command: {}\nExit code: {}\nError output:\n{}",
            self.command, self.exit_code, self.output
        )
    }
}
