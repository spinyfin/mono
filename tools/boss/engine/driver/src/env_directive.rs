//! Environment adjustments a [`super::SpawnPlan`] applies to the worker pane
//! shell before its command runs.

use std::path::PathBuf;

/// One environment adjustment a [`super::SpawnPlan`] applies to the worker pane
/// shell before its `command` runs.
///
/// A plain `Vec<(String, String)>` of sets cannot express Claude's
/// requirement to *unset* `ANTHROPIC_API_KEY` (so the worker authenticates
/// via OAuth credentials instead of a stray API key inherited from the
/// user's shell profile) — hence the directive shape instead of bare pairs.
/// [`Self::ExportFromFile`] exists so a secret can reach the pane as
/// `export K="$(cat path)"` without writing the value into
/// `<workspace>/.boss/initial-input.sh` or argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvDirective {
    /// `export <0>=<1>` in the pane shell before `command` runs.
    Set(String, String),
    /// `unset <0>` in the pane shell before `command` runs.
    Unset(String),
    /// `export <0>="$(cat <1>)"` — the script and argv contain only the path.
    ExportFromFile(String, PathBuf),
}

impl EnvDirective {
    /// The environment variable this directive names.
    pub fn variable_name(&self) -> &str {
        match self {
            Self::Set(key, _) | Self::Unset(key) | Self::ExportFromFile(key, _) => key,
        }
    }

    /// Apply this directive to a direct Rust `Command`. [`Self::ExportFromFile`]
    /// reads the file and sets the variable; a read failure removes it so a
    /// missing secret cannot leak an inherited value.
    pub fn apply_to_command(&self, command: &mut std::process::Command) {
        match self {
            Self::Set(key, value) => {
                command.env(key, value);
            }
            Self::Unset(key) => {
                command.env_remove(key);
            }
            Self::ExportFromFile(key, path) => match std::fs::read_to_string(path) {
                Ok(contents) => {
                    command.env(key, contents.trim_end_matches(['\n', '\r']));
                }
                Err(_) => {
                    command.env_remove(key);
                }
            },
        }
    }
}

/// Render one [`EnvDirective`] as a shell statement to prepend to a worker
/// pane's spawn command. Generic over every driver: the caller turns `Set` /
/// `Unset` / `ExportFromFile` into shell syntax but never knows which
/// variables a driver names.
pub fn render_env_directive(directive: &EnvDirective) -> String {
    match directive {
        EnvDirective::Set(key, value) => format!("export {key}={}; ", boss_ssh_transport::shell_quote(value)),
        EnvDirective::Unset(key) => format!("unset {key}; "),
        EnvDirective::ExportFromFile(key, path) => format!(
            "export {key}=\"$(cat {})\"; ",
            boss_ssh_transport::shell_quote(&path.display().to_string())
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{EnvDirective, render_env_directive};

    #[test]
    fn export_from_file_render_contains_only_the_path() {
        let path = std::path::PathBuf::from("/tmp/bedrock-token");
        let rendered = render_env_directive(&EnvDirective::ExportFromFile(
            "AWS_BEARER_TOKEN_BEDROCK".to_owned(),
            path.clone(),
        ));
        assert_eq!(
            rendered,
            "export AWS_BEARER_TOKEN_BEDROCK=\"$(cat '/tmp/bedrock-token')\"; "
        );
        assert!(!rendered.contains("secret"));
        assert_eq!(
            EnvDirective::ExportFromFile("AWS_BEARER_TOKEN_BEDROCK".to_owned(), path).variable_name(),
            "AWS_BEARER_TOKEN_BEDROCK"
        );
    }
}
