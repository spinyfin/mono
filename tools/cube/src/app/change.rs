//! `cube change` and `cube pr` dispatch, plus the shared `--body-file`
//! resolution used by the PR verbs.

use std::path::{Path, PathBuf};

use serde_json::json;
use uuid::Uuid;

use crate::cli::{ChangeCommand, PrCommand};
use crate::command_runner::{CommandInvocation, CommandRunner};
use crate::metadata::ChangeRecord;
use crate::store::Store;

use crate::app::errors::{CubeError, Result, RunResult};
use crate::app::jj::{current_change_identity, run_jj};
use crate::app::pr::{pr_create, pr_update};
use crate::app::provision::find_workspace_record;
use crate::app::util::current_epoch_s;

pub(super) fn run_change(
    command: ChangeCommand,
    database_path: Option<&Path>,
    runner: &dyn CommandRunner,
) -> Result<RunResult> {
    let mut store = if let Some(path) = database_path {
        Store::open_at(path)?
    } else {
        Store::open_default()?
    };

    match command {
        ChangeCommand::Create(args) => {
            let workspace_path = PathBuf::from(&args.workspace);
            let record = find_workspace_record(runner, &mut store, database_path, &workspace_path)?
                .ok_or_else(|| CubeError::WorkspaceNotFound(args.workspace.clone()))?;

            run_jj(
                runner,
                database_path,
                &CommandInvocation {
                    cwd: workspace_path.clone(),
                    program: "jj".to_string(),
                    args: vec!["describe".to_string(), "-m".to_string(), args.title.clone()],
                    env: vec![],
                },
            )?;

            let identity = current_change_identity(runner, database_path, &workspace_path)?;
            let record = ChangeRecord {
                change_id: format!("chg_{}", Uuid::new_v4().simple()),
                repo: record.repo,
                workspace_path,
                parent_change_id: None,
                title: args.title,
                jj_change_id: identity.jj_change_id,
                head_commit: identity.head_commit,
                created_at_epoch_s: current_epoch_s()?,
            };

            RunResult::new(
                format!("Created change `{}`.", record.change_id),
                json!({
                    "change": record,
                }),
            )
        }
    }
}

pub(super) fn run_pr(command: PrCommand, runner: &dyn CommandRunner) -> Result<RunResult> {
    match command {
        PrCommand::Create(args) => pr_create(args, runner),
        PrCommand::Update(args) => pr_update(args, runner),
    }
}

/// Returns true if `path` is a reference to stdin (`/dev/stdin`, `-`, `/dev/fd/0`).
pub(super) fn is_stdin_path(path: &str) -> bool {
    matches!(path, "/dev/stdin" | "-" | "/dev/fd/0")
}

/// Resolve `--body-file <path>` to a concrete filesystem path, materialising
/// stdin and pipe/FIFO sources eagerly.
///
/// Returns `(resolved_path_string, Option<temp_file_path>)`.  When a temp
/// file was created the caller is responsible for deleting it (the `PathBuf`
/// is returned so the caller can `fs::remove_file` it after the subprocess
/// finishes).
///
/// Fails loudly if the body source is empty — an empty description is almost
/// certainly a bug, not intentional.
pub(super) fn resolve_body_file(path: &str) -> Result<(String, Option<PathBuf>)> {
    use std::io::Read;

    // Decide whether we need to slurp the content into memory.
    let is_stdin_like = is_stdin_path(path);

    #[cfg(unix)]
    let is_pipe_or_special = if is_stdin_like {
        true
    } else {
        use std::os::unix::fs::FileTypeExt;
        match std::fs::metadata(path) {
            Ok(meta) => meta.file_type().is_fifo() || meta.file_type().is_char_device(),
            Err(_) => false,
        }
    };

    #[cfg(not(unix))]
    let is_pipe_or_special = is_stdin_like;

    if is_pipe_or_special {
        // Slurp eagerly before any subprocess can race on the fd.
        let mut content = String::new();
        if is_stdin_like {
            std::io::stdin().read_to_string(&mut content).map_err(CubeError::Io)?;
        } else {
            std::fs::File::open(path)
                .and_then(|mut f| f.read_to_string(&mut content))
                .map_err(CubeError::Io)?;
        }

        if content.trim().is_empty() {
            return Err(CubeError::InvalidArgument(format!(
                "--body-file `{path}` produced empty content; \
                 refusing to create a PR with no description"
            )));
        }

        // Write to a uniquely-named temp file so gh pr create can open it as
        // a regular file (no race, no /dev/stdin weirdness in the subprocess).
        let tmp_path = std::env::temp_dir().join(format!("cube-pr-body-{}.md", Uuid::new_v4()));
        std::fs::write(&tmp_path, content.as_bytes()).map_err(CubeError::Io)?;
        let tmp_path_str = tmp_path.display().to_string();
        Ok((tmp_path_str, Some(tmp_path)))
    } else {
        // Regular file path — validate it exists and is non-empty.
        let meta =
            std::fs::metadata(path).map_err(|e| CubeError::InvalidArgument(format!("--body-file `{path}`: {e}")))?;
        if meta.len() == 0 {
            return Err(CubeError::InvalidArgument(format!(
                "--body-file `{path}` is empty; \
                 refusing to create a PR with no description"
            )));
        }
        Ok((path.to_string(), None))
    }
}
