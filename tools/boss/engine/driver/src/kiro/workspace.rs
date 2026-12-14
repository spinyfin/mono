//! Ownership of the empty workspace scope reserved for Kiro. Agent profiles
//! remain in private KIRO_HOME; an ownership receipt outside the checkout lets
//! a later run reclaim our empty directories without accepting foreign config.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryIdentity {
    pub dev: u64,
    pub ino: u64,
}

impl DirectoryIdentity {
    fn read(path: &Path) -> anyhow::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_dir(),
            "Kiro workspace directory {} is not a directory",
            path.display()
        );
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    pub(super) fn matches(&self, path: &Path) -> bool {
        matches!(Self::read(path), Ok(identity) if identity == *self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDirectories {
    pub root: DirectoryIdentity,
    pub agents: DirectoryIdentity,
}

#[derive(Serialize, Deserialize)]
struct Ownership {
    run_id: String,
    workspace: PathBuf,
    directories: WorkspaceDirectories,
    created_root: bool,
    gitignore_identity: Option<(u64, u64)>,
}

pub(super) fn receipt_path(workspace: &Path, ownership_root: &Path) -> PathBuf {
    let key = super::integrity::workspace_root_key(&[workspace.to_path_buf()]);
    ownership_root.join(format!("{key}.json"))
}

pub(super) fn ownership_root() -> anyhow::Result<PathBuf> {
    // Workspace residue outlives temporary Kiro homes, including a reboot or
    // temporary-directory cleanup. Reuse Boss's durable artifact storage.
    Ok(crate::transcript_store::transcript_store_root()?.join("kiro-workspace-ownership"))
}

fn read(workspace: &Path, ownership_root: &Path) -> anyhow::Result<Option<Ownership>> {
    let path = receipt_path(workspace, ownership_root);
    super::home::check_private_entry(path.parent().context("workspace ownership parent")?)?;
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => {
            result?;
        }
    }
    super::home::check_private_entry(&path)?;
    let ownership: Ownership = serde_json::from_slice(&fs::read(path)?)?;
    let canonical = match fs::canonicalize(workspace) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            anyhow::bail!("Kiro workspace ownership path missing");
        }
        result => result?,
    };
    ensure!(
        ownership.workspace == canonical,
        "Kiro workspace ownership path mismatch"
    );
    Ok(Some(ownership))
}

/// Only the exact directory we created, still empty, can pass scope checks.
pub(super) fn owned_agents(workspace: &Path) -> anyhow::Result<Option<WorkspaceDirectories>> {
    let Some(ownership) = read(workspace, &ownership_root()?)? else {
        return Ok(None);
    };
    let root = workspace.join(".kiro");
    let agents = root.join("agents");
    Ok((ownership.directories.root.matches(&root)
        && ownership.directories.agents.matches(&agents)
        && fs::read_dir(agents)?.next().is_none())
    .then_some(ownership.directories))
}

/// Reserve the scope before Kiro runs. Never adopt an existing agents directory:
/// even an empty one needs an earlier Boss receipt to be reclaimed first.
pub(super) fn prepare(workspace: &Path, run_id: &str) -> anyhow::Result<PathBuf> {
    super::integrity::verify_workspace_scopes(workspace)?;
    let ownership_root = ownership_root()?;
    crate::runtime_location::outside_workspace(&ownership_root, workspace)?;
    reclaim(workspace, None, &ownership_root)?;
    super::integrity::verify_workspace_scopes(workspace)?;
    let root = workspace.join(".kiro");
    let created_root = !root.exists();
    let receipt = receipt_path(workspace, &ownership_root);
    let receipt_parent = receipt.parent().context("workspace ownership parent")?;
    fs::create_dir_all(receipt_parent)?;
    super::home::check_private_entry(receipt_parent)?;
    // Stage on the workspace filesystem so rename/hard_link cannot EXDEV.
    // A crash leaves a `.boss-kiro-stage-*` directory in the workspace root,
    // which the integrity check does not refuse.
    let staging = tempfile::Builder::new()
        .prefix(".boss-kiro-stage-")
        .tempdir_in(workspace)?;
    let staged_root = staging.path().join("kiro");
    fs::create_dir(&staged_root)?;
    let agents = staged_root.join("agents");
    fs::create_dir(&agents)?;
    let ignore = root.join(".gitignore");
    let created_gitignore = !ignore.exists();
    if created_gitignore {
        crate::initial_prompt::write_private(&staged_root.join(".gitignore"), b"*\n")?;
    }
    let ownership = Ownership {
        run_id: run_id.to_owned(),
        workspace: workspace.to_path_buf(),
        directories: WorkspaceDirectories {
            root: DirectoryIdentity::read(if created_root { &staged_root } else { &root })?,
            agents: DirectoryIdentity::read(&agents)?,
        },
        created_root,
        gitignore_identity: if created_gitignore {
            let meta = fs::symlink_metadata(staged_root.join(".gitignore"))?;
            Some((meta.dev(), meta.ino()))
        } else {
            None
        },
    };
    // Publish the receipt before exposing any new workspace directory. A crash
    // between publication and rename is recoverable; absence is harmless.
    boss_engine_utils::atomic_blob::write_blob_atomic_with_mode(&receipt, &serde_json::to_vec(&ownership)?, 0o600)?;
    if let Err(error) = publish_staged_entries(
        workspace,
        created_root,
        created_gitignore,
        &staged_root,
        &agents,
        &root,
        &ignore,
    ) {
        // Agents already landed: keep the receipt so a later reclaim can take
        // the recorded directory. Never copy after recording an inode.
        if created_root || !root.join("agents").exists() {
            let _ = fs::remove_file(&receipt);
        }
        return Err(error).context("publishing Kiro workspace directories");
    }
    Ok(ownership_root)
}

fn publish_staged_entries(
    #[cfg_attr(not(test), allow(unused_variables))] workspace: &Path,
    created_root: bool,
    created_gitignore: bool,
    staged_root: &Path,
    agents: &Path,
    root: &Path,
    ignore: &Path,
) -> io::Result<()> {
    #[cfg(test)]
    if test_hooks::take_publish_exdev(workspace) {
        return Err(io::Error::new(io::ErrorKind::CrossesDevices, "cross-device link"));
    }
    if created_root {
        fs::rename(staged_root, root)?;
    } else {
        fs::rename(agents, root.join("agents"))?;
        if created_gitignore {
            fs::hard_link(staged_root.join(".gitignore"), ignore)?;
        }
    }
    Ok(())
}

/// Remove only empty owned directories. A replaced directory, a symlink or any
/// foreign file makes cleanup fail closed, retaining both content and receipt.
pub(super) fn reclaim(workspace: &Path, run_id: Option<&str>, ownership_root: &Path) -> anyhow::Result<()> {
    let receipt = receipt_path(workspace, ownership_root);
    if !workspace.exists() {
        match fs::remove_file(&receipt) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result.map_err(Into::into),
        }
    } else {
        reclaim_existing(workspace, run_id, ownership_root, &receipt)
    }
}

fn reclaim_existing(
    workspace: &Path,
    run_id: Option<&str>,
    ownership_root: &Path,
    receipt: &Path,
) -> anyhow::Result<()> {
    let Some(ownership) = read(workspace, ownership_root)? else {
        return Ok(());
    };
    if run_id.is_some_and(|run| run != ownership.run_id) {
        return Ok(());
    }
    let root = workspace.join(".kiro");
    let agents = root.join("agents");
    if fs::symlink_metadata(&root).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
        fs::remove_file(receipt)?;
        return Ok(());
    }
    let agents_present = fs::symlink_metadata(&agents).is_ok();
    let stale = !ownership.directories.root.matches(&root)
        || gitignore_identity_mismatch(&ownership, &root)?
        || (agents_present && !ownership.directories.agents.matches(&agents));
    if stale {
        if run_id.is_none() && !agents_present && kiro_tree_is_only_allowed_gitignore(&root)? {
            fs::remove_file(receipt)?;
            return Ok(());
        }
        ensure!(
            ownership.directories.root.matches(&root),
            "Kiro workspace ownership changed: {}",
            root.display()
        );
        if agents_present {
            ensure!(
                ownership.directories.agents.matches(&agents),
                "Kiro workspace ownership changed: {}",
                agents.display()
            );
        }
        ensure!(
            !gitignore_identity_mismatch(&ownership, &root)?,
            "Kiro workspace gitignore changed: {}",
            root.join(".gitignore").display()
        );
    }
    if agents_present {
        ensure!(
            ownership.directories.agents.matches(&agents),
            "Kiro workspace ownership changed: {}",
            agents.display()
        );
        // remove_dir is deliberately non-recursive and refuses newly added files too.
        fs::remove_dir(&agents)
            .with_context(|| format!("reclaiming empty Boss-owned Kiro directory {}", agents.display()))?;
        tracing::info!(path = %agents.display(), previous_run = %ownership.run_id, "reclaimed empty Boss-owned Kiro workspace directory");
    }
    if let Some(identity) = ownership.gitignore_identity {
        let ignore = root.join(".gitignore");
        if fs::symlink_metadata(&ignore).is_ok() {
            let meta = fs::symlink_metadata(&ignore)?;
            ensure!(
                meta.is_file() && (meta.dev(), meta.ino()) == identity && fs::read(&ignore)? == b"*\n",
                "Kiro workspace gitignore changed: {}",
                ignore.display()
            );
            fs::remove_file(ignore)?;
        }
    }
    if ownership.created_root {
        fs::remove_dir(&root)?;
    }
    fs::remove_file(receipt)?;
    Ok(())
}

fn gitignore_identity_mismatch(ownership: &Ownership, root: &Path) -> anyhow::Result<bool> {
    let Some(identity) = ownership.gitignore_identity else {
        return Ok(false);
    };
    let ignore = root.join(".gitignore");
    match fs::symlink_metadata(&ignore) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("stat Kiro workspace gitignore"),
        Ok(meta) => Ok(!(meta.is_file() && (meta.dev(), meta.ino()) == identity && fs::read(&ignore)? == b"*\n")),
    }
}

fn kiro_tree_is_only_allowed_gitignore(root: &Path) -> anyhow::Result<bool> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if entry.file_name() == ".gitignore" && meta.is_file() && fs::read(&path)? == b"*\n" {
            continue;
        }
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
pub(super) mod test_hooks {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static PENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub fn fail_next_publish_exdev(workspace: &Path) {
        let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        PENDING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(workspace);
    }

    pub fn take_publish_exdev(workspace: &Path) -> bool {
        let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let mut pending = PENDING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        pending
            .iter()
            .position(|path| *path == workspace)
            .map(|index| pending.remove(index))
            .is_some()
    }
}
