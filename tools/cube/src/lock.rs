use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use fs4::fs_std::FileExt;

use crate::app::CubeError;

pub struct RepoLock {
    file: Option<File>,
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            // Closing alone leaves flock held while another thread's forked
            // child retains a duplicate descriptor before exec.
            let _ = FileExt::unlock(file);
        }
    }
}

/// The jj repo directory shared by every workspace of the store `cwd` belongs
/// to (the `.jj/repo` of the colocated source checkout, even from a secondary
/// workspace).
pub fn shared_repo_dir(cwd: &Path) -> Result<PathBuf, CubeError> {
    let marker = cwd
        .ancestors()
        .map(|p| p.join(".jj/repo"))
        .find(|p| p.exists())
        .ok_or_else(|| CubeError::InvalidArgument(format!("no jj repository in {}", cwd.display())))?;
    resolve_repo_marker(&marker)
}

/// Resolve only this workspace's marker, without walking its ancestors.
pub(crate) fn workspace_repo_dir(workspace: &Path) -> Option<PathBuf> {
    resolve_repo_marker(&workspace.join(".jj/repo")).ok()
}

/// The git directory behind the shared jj store, resolved through
/// `store/git_target` so both colocated (`../../../.git`) and internal
/// (`git`) stores work.
pub fn shared_git_dir(cwd: &Path) -> Result<PathBuf, CubeError> {
    let store = shared_repo_dir(cwd)?.join("store");
    let pointer = store.join("git_target");
    let target = std::fs::read_to_string(&pointer)
        .map_err(|error| io_context(error, format!("reading {}", pointer.display())))?;
    let path = store.join(target.trim());
    std::fs::canonicalize(&path).map_err(|error| {
        io_context(
            error,
            format!("resolving {} (from {})", path.display(), pointer.display()),
        )
    })
}

fn io_context(source: std::io::Error, context: String) -> CubeError {
    CubeError::Io(std::io::Error::new(source.kind(), format!("{context}: {source}")))
}

fn resolve_repo_marker(marker: &Path) -> Result<PathBuf, CubeError> {
    let repo = if marker.is_dir() {
        marker.to_path_buf()
    } else {
        let target = std::fs::read_to_string(marker).map_err(CubeError::Io)?;
        marker.parent().unwrap().join(target.trim())
    };
    std::fs::canonicalize(repo).map_err(CubeError::Io)
}

impl RepoLock {
    /// Own an already-held shared or exclusive lock and unlock it on drop.
    pub(crate) fn from_locked_file(file: File) -> Self {
        Self { file: Some(file) }
    }

    /// Transfer the locked file to a detached child without a lock-free gap.
    pub(crate) fn into_file(mut self) -> File {
        self.file.take().expect("locked file")
    }

    /// Serialize git remote changes and temporary-remote fetches across processes
    /// sharing the store `cwd` belongs to. jj rewrites the store's git config
    /// for each remote change under a fail-fast lock, so unserialized
    /// concurrent changes make one side fail. Separate from
    /// the pool/registry lock. Fetches share it to avoid git's shallow.lock race.
    pub fn for_git_remotes(cwd: &Path) -> Result<Self, CubeError> {
        crate::lock::RepoLock::acquire(&shared_repo_dir(cwd)?.join("cube-git-remotes.lock"))
    }

    pub fn acquire(lock_path: &Path) -> Result<Self, CubeError> {
        Self::open_and_lock(lock_path, true)?.ok_or_else(|| unreachable!("a blocking lock always acquires"))
    }

    /// Take the lock if nobody holds it; `None` when it is held elsewhere.
    pub fn try_acquire(lock_path: &Path) -> Result<Option<Self>, CubeError> {
        Self::open_and_lock(lock_path, false)
    }

    fn open_and_lock(lock_path: &Path, blocking: bool) -> Result<Option<Self>, CubeError> {
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent).map_err(|e| CubeError::LockIo {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|e| CubeError::LockIo {
                path: lock_path.to_path_buf(),
                source: e,
            })?;
        let io_error = |source| CubeError::LockIo {
            path: lock_path.to_path_buf(),
            source,
        };
        if blocking {
            FileExt::lock_exclusive(&file).map_err(io_error)?;
        } else if !FileExt::try_lock_exclusive(&file).map_err(io_error)? {
            return Ok(None);
        }
        Ok(Some(Self::from_locked_file(file)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    #[test]
    fn acquire_creates_parent_dir() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("nested/locks/repo.lock");
        let _lock = RepoLock::acquire(&lock_path).unwrap();
        assert!(lock_path.parent().unwrap().is_dir());
    }

    #[test]
    fn try_acquire_reports_a_held_lock_instead_of_waiting() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("repo.lock");
        let held = RepoLock::try_acquire(&lock_path).unwrap().expect("free lock");
        assert!(RepoLock::try_acquire(&lock_path).unwrap().is_none());
        drop(held);
        assert!(RepoLock::try_acquire(&lock_path).unwrap().is_some());
    }

    #[test]
    fn drop_releases_so_reacquire_succeeds() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("repo.lock");
        let lock = RepoLock::acquire(&lock_path).unwrap();
        drop(lock);
        let _again = RepoLock::acquire(&lock_path).unwrap();
    }

    #[test]
    fn drop_releases_even_with_a_duplicated_descriptor() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("repo.lock");
        let held = RepoLock::acquire(&lock_path).unwrap();
        // A concurrent process spawn can inherit the descriptor between fork
        // and exec; closing only the parent's copy does not release flock.
        let inherited = held.file.as_ref().unwrap().try_clone().unwrap();
        drop(held);
        assert!(RepoLock::try_acquire(&lock_path).unwrap().is_some());
        drop(inherited);
    }

    #[test]
    fn into_file_preserves_the_lock_until_the_receiver_releases_it() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("repo.lock");
        let held = RepoLock::acquire(&lock_path).unwrap().into_file();
        assert!(RepoLock::try_acquire(&lock_path).unwrap().is_none());
        FileExt::unlock(&held).unwrap();
        assert!(RepoLock::try_acquire(&lock_path).unwrap().is_some());
    }

    #[test]
    fn second_acquire_blocks_until_first_drops() {
        let dir = tempdir().unwrap();
        let lock_path = dir.path().join("contention.lock");
        let holder_path = lock_path.clone();
        let waiter_path = lock_path.clone();

        let (acquired_tx, acquired_rx) = mpsc::channel();
        let hold_for = Duration::from_millis(150);

        let holder = thread::spawn(move || {
            let lock = RepoLock::acquire(&holder_path).unwrap();
            acquired_tx.send(()).unwrap();
            thread::sleep(hold_for);
            drop(lock);
        });

        acquired_rx.recv().unwrap();
        let waited_from = Instant::now();
        let _waiter = RepoLock::acquire(&waiter_path).unwrap();
        let elapsed = waited_from.elapsed();

        holder.join().unwrap();

        assert!(
            elapsed >= Duration::from_millis(50),
            "second acquire returned in {elapsed:?}, expected to block until holder dropped"
        );
    }
}
