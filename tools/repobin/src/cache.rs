use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use fs4::fs_std::FileExt;
use sha2::{Digest, Sha256};

use crate::app::RepobinError;

const REFRESH_TTL_DEFAULT: Duration = Duration::from_secs(300);
const TTL_ENV: &str = "REPOBIN_DEFAULTS_TTL_SECS";
const CACHE_DIR_ENV: &str = "REPOBIN_CACHE_DIR";

pub fn cache_root_from_env() -> Result<PathBuf, RepobinError> {
    if let Some(value) = env::var_os(CACHE_DIR_ENV) {
        return Ok(PathBuf::from(value));
    }
    if let Some(value) = env::var_os("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(value).join("repobin"));
    }
    if let Some(home) = env::var_os("HOME") {
        return Ok(PathBuf::from(home).join(".cache/repobin"));
    }
    Err(RepobinError::MissingHomeDirectory)
}

#[derive(Debug, Clone)]
pub struct RepoCache {
    pub url: String,
    pub dir: PathBuf,
    pub checkout: PathBuf,
}

impl RepoCache {
    pub fn for_url(root: &Path, url: &str) -> Self {
        let dir = root.join("repos").join(repo_dir_name(url));
        let checkout = dir.join("checkout");
        Self {
            url: url.to_string(),
            dir,
            checkout,
        }
    }

    pub fn pinned_checkout_dir(&self) -> PathBuf {
        self.dir.join("pinned").join("checkout")
    }

    /// Checkout slot for a tag-pinned tool, keyed by the resolved commit SHA so
    /// multiple pinned versions of the same repo (different tags) coexist
    /// without thrashing a single slot, and so the dispatch cache — which keys
    /// on the checkout path — never serves one tag's binary for another.
    pub fn commit_checkout_dir(&self, sha: &str) -> PathBuf {
        self.dir.join("pins").join(sha).join("checkout")
    }

    pub fn lock(self) -> Result<RepoCacheLock, RepobinError> {
        let lock_file = lock_exclusive_file(&self.dir, "lock", None)?;
        Ok(RepoCacheLock {
            cache: self,
            _lock: lock_file,
        })
    }
}

/// Create `dir` if needed, open `dir/file_name`, and acquire an exclusive flock.
///
/// When `contention_label` is `Some` and the lock is already held by another
/// process, prints a single line on stderr before blocking so waiting callers
/// do not appear hung.
pub(crate) fn lock_exclusive_file(
    dir: &Path,
    file_name: &str,
    contention_label: Option<&str>,
) -> Result<File, RepobinError> {
    lock_exclusive_file_with_notice(dir, file_name, |lock_path| {
        if let Some(label) = contention_label {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(stderr, "repobin: waiting for {label} lock at {}", lock_path.display());
            let _ = stderr.flush();
        }
    })
}

fn lock_exclusive_file_with_notice<F>(dir: &Path, file_name: &str, on_contended: F) -> Result<File, RepobinError>
where
    F: FnOnce(&Path),
{
    lock_exclusive_file_until(dir, file_name, on_contended, None)
}

pub(crate) fn lock_exclusive_file_until(
    dir: &Path,
    file_name: &str,
    on_contended: impl FnOnce(&Path),
    deadline: Option<std::time::Instant>,
) -> Result<File, RepobinError> {
    fs::create_dir_all(dir).map_err(|source| RepobinError::CreateCacheDir {
        path: dir.to_path_buf(),
        source,
    })?;
    let lock_path = dir.join(file_name);
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| RepobinError::OpenCacheLock {
            path: lock_path.clone(),
            source,
        })?;
    match FileExt::try_lock_exclusive(&lock_file) {
        Ok(true) => Ok(lock_file),
        Ok(false) => {
            on_contended(&lock_path);
            if let Some(deadline) = deadline {
                loop {
                    match FileExt::try_lock_exclusive(&lock_file) {
                        Ok(true) => break,
                        Ok(false) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(
                                Duration::from_millis(10)
                                    .min(deadline.saturating_duration_since(std::time::Instant::now())),
                            );
                        }
                        result => {
                            return Err(RepobinError::AcquireCacheLock {
                                path: lock_path,
                                source: result.err().unwrap_or_else(|| {
                                    io::Error::new(io::ErrorKind::TimedOut, "output-base lock deadline exceeded")
                                }),
                            });
                        }
                    }
                }
            } else {
                FileExt::lock_exclusive(&lock_file).map_err(|source| RepobinError::AcquireCacheLock {
                    path: lock_path,
                    source,
                })?;
            }
            Ok(lock_file)
        }
        Err(source) => Err(RepobinError::AcquireCacheLock {
            path: lock_path,
            source,
        }),
    }
}

#[derive(Debug)]
pub struct RepoCacheLock {
    cache: RepoCache,
    _lock: File,
}

#[derive(Debug, Clone)]
pub enum EnsureOutcome {
    Cloned { head: String },
    Updated { head: String },
    Cached { head: String, refreshed: bool },
    Pinned { head: String },
}

impl EnsureOutcome {
    pub fn head(&self) -> &str {
        match self {
            Self::Cloned { head } | Self::Updated { head } | Self::Cached { head, .. } | Self::Pinned { head } => head,
        }
    }

    pub fn note(&self) -> &'static str {
        match self {
            Self::Cloned { .. } => "cloned",
            Self::Updated { .. } => "updated",
            Self::Cached { refreshed: true, .. } => "up to date",
            Self::Cached { refreshed: false, .. } => "cached",
            Self::Pinned { .. } => "pinned",
        }
    }
}

impl RepoCacheLock {
    pub fn cache(&self) -> &RepoCache {
        &self.cache
    }

    pub fn ensure_up_to_date(&self) -> Result<EnsureOutcome, RepobinError> {
        if !self.cache.checkout.join(".git").is_dir() {
            self.clone_initial()?;
            self.update_fetch_stamp()?;
            return Ok(EnsureOutcome::Cloned {
                head: read_head(&self.cache.checkout)?,
            });
        }

        if self.fetch_within_ttl()? {
            return Ok(EnsureOutcome::Cached {
                head: read_head(&self.cache.checkout)?,
                refreshed: false,
            });
        }

        let local = read_head(&self.cache.checkout)?;
        let remote = ls_remote_head(&self.cache.checkout)?;
        if local == remote {
            self.update_fetch_stamp()?;
            return Ok(EnsureOutcome::Cached {
                head: local,
                refreshed: true,
            });
        }
        fetch_and_reset(&self.cache.checkout)?;
        let head = read_head(&self.cache.checkout)?;
        self.update_fetch_stamp()?;
        Ok(EnsureOutcome::Updated { head })
    }

    pub fn ensure_at_sha(
        &self,
        sha: &str,
        tool_name: &str,
        defaults_path: &Path,
    ) -> Result<EnsureOutcome, RepobinError> {
        let pinned_dir = self.cache.dir.join("pinned");
        let pinned_checkout = pinned_dir.join("checkout");

        fs::create_dir_all(&pinned_dir).map_err(|source| RepobinError::CreateCacheDir {
            path: pinned_dir.clone(),
            source,
        })?;

        // Reuse existing pinned checkout if it is already at the requested SHA.
        if pinned_checkout.join(".git").is_dir() {
            if let Ok(current) = read_head(&pinned_checkout)
                && sha_matches(&current, sha)
            {
                return Ok(EnsureOutcome::Pinned { head: current });
            }
            // Wrong SHA or unreadable — remove and reclone.
            fs::remove_dir_all(&pinned_checkout).map_err(|source| RepobinError::WriteCacheMetadata {
                path: pinned_checkout.clone(),
                source,
            })?;
        }

        // Full clone so any reachable SHA is available.
        self.clone_full(&pinned_checkout)?;

        if !sha_reachable(&pinned_checkout, sha) {
            let _ = fs::remove_dir_all(&pinned_checkout);
            return Err(RepobinError::PinnedShaUnreachable {
                tool: tool_name.to_string(),
                sha: sha.to_string(),
                defaults_path: defaults_path.to_path_buf(),
            });
        }

        checkout_sha(&pinned_checkout, sha)?;
        let head = read_head(&pinned_checkout)?;
        Ok(EnsureOutcome::Pinned { head })
    }

    /// Ensure a full checkout of `sha` exists in its per-SHA slot. The SHA is
    /// expected to be a resolved tag commit (see [`resolve_tag`]); if it is not
    /// reachable in the remote, returns [`RepobinError::PinnedShaUnreachable`].
    pub fn ensure_at_commit(
        &self,
        sha: &str,
        tool_name: &str,
        lock_path: &Path,
    ) -> Result<EnsureOutcome, RepobinError> {
        let checkout = self.cache.commit_checkout_dir(sha);

        // Reuse the existing checkout if it is already at the requested SHA.
        if checkout.join(".git").is_dir() {
            if let Ok(current) = read_head(&checkout)
                && sha_matches(&current, sha)
            {
                return Ok(EnsureOutcome::Pinned { head: current });
            }
            fs::remove_dir_all(&checkout).map_err(|source| RepobinError::WriteCacheMetadata {
                path: checkout.clone(),
                source,
            })?;
        }

        if let Some(parent) = checkout.parent() {
            fs::create_dir_all(parent).map_err(|source| RepobinError::CreateCacheDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        // Full clone so any reachable commit (the tag's target) is available.
        self.clone_full(&checkout)?;

        if !sha_reachable(&checkout, sha) {
            let _ = fs::remove_dir_all(&checkout);
            return Err(RepobinError::PinnedShaUnreachable {
                tool: tool_name.to_string(),
                sha: sha.to_string(),
                defaults_path: lock_path.to_path_buf(),
            });
        }

        checkout_sha(&checkout, sha)?;
        let head = read_head(&checkout)?;
        Ok(EnsureOutcome::Pinned { head })
    }

    fn clone_full(&self, checkout: &Path) -> Result<(), RepobinError> {
        let output = Command::new("git")
            .arg("clone")
            .arg(&self.cache.url)
            .arg(checkout)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|source| RepobinError::SpawnGit {
                action: "clone".to_string(),
                source,
            })?;
        forward_to_stderr(&output.stdout);
        forward_to_stderr(&output.stderr);
        if !output.status.success() {
            return Err(RepobinError::GitFailed {
                action: format!("clone {}", self.cache.url),
                status: output.status.code(),
            });
        }
        Ok(())
    }

    fn clone_initial(&self) -> Result<(), RepobinError> {
        if self.cache.checkout.exists() {
            fs::remove_dir_all(&self.cache.checkout).map_err(|source| RepobinError::WriteCacheMetadata {
                path: self.cache.checkout.clone(),
                source,
            })?;
        }
        let output = Command::new("git")
            .arg("clone")
            .arg("--depth=1")
            .arg("--single-branch")
            .arg(&self.cache.url)
            .arg(&self.cache.checkout)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|source| RepobinError::SpawnGit {
                action: "clone".to_string(),
                source,
            })?;
        forward_to_stderr(&output.stdout);
        forward_to_stderr(&output.stderr);
        if !output.status.success() {
            return Err(RepobinError::GitFailed {
                action: format!("clone {}", self.cache.url),
                status: output.status.code(),
            });
        }
        let url_path = self.cache.dir.join("url");
        fs::write(&url_path, &self.cache.url)
            .map_err(|source| RepobinError::WriteCacheMetadata { path: url_path, source })?;
        Ok(())
    }

    fn fetch_within_ttl(&self) -> Result<bool, RepobinError> {
        let ttl = parse_ttl();
        if ttl.is_zero() {
            return Ok(false);
        }
        let stamp = self.cache.dir.join("fetch_stamp");
        let metadata = match stamp.metadata() {
            Ok(metadata) => metadata,
            Err(_) => return Ok(false),
        };
        let Ok(modified) = metadata.modified() else {
            return Ok(false);
        };
        let elapsed = SystemTime::now().duration_since(modified).unwrap_or(Duration::ZERO);
        Ok(elapsed < ttl)
    }

    fn update_fetch_stamp(&self) -> Result<(), RepobinError> {
        let stamp = self.cache.dir.join("fetch_stamp");
        File::create(&stamp).map_err(|source| RepobinError::WriteCacheMetadata { path: stamp, source })?;
        Ok(())
    }
}

fn read_head(checkout: &Path) -> Result<String, RepobinError> {
    let output = Command::new("git")
        .arg("rev-parse")
        .arg("HEAD")
        .current_dir(checkout)
        .output()
        .map_err(|source| RepobinError::SpawnGit {
            action: "rev-parse".to_string(),
            source,
        })?;
    if !output.status.success() {
        return Err(RepobinError::GitFailed {
            action: "rev-parse HEAD".to_string(),
            status: output.status.code(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn ls_remote_head(checkout: &Path) -> Result<String, RepobinError> {
    let output = Command::new("git")
        .arg("ls-remote")
        .arg("origin")
        .arg("HEAD")
        .current_dir(checkout)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| RepobinError::SpawnGit {
            action: "ls-remote".to_string(),
            source,
        })?;
    forward_to_stderr(&output.stderr);
    if !output.status.success() {
        return Err(RepobinError::GitFailed {
            action: "ls-remote origin HEAD".to_string(),
            status: output.status.code(),
        });
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let sha = raw
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .map(str::to_string)
        .ok_or_else(|| RepobinError::GitFailed {
            action: "ls-remote origin HEAD".to_string(),
            status: None,
        })?;
    Ok(sha)
}

/// Resolve a version tag in `repo_url` to its commit SHA via `git ls-remote`,
/// without cloning. For annotated tags the peeled commit (`<tag>^{}`) is
/// preferred over the tag-object SHA so the result is always a commit. Returns
/// [`RepobinError::TagNotFound`] if the remote has no such tag.
///
/// This is the deterministic source-acquisition step for pinned tools: a tag
/// resolves to exactly one commit, which the per-SHA checkout then builds.
pub fn resolve_tag(tool_name: &str, repo_url: &str, tag: &str) -> Result<String, RepobinError> {
    let direct = format!("refs/tags/{tag}");
    let peeled = format!("refs/tags/{tag}^{{}}");
    let output = Command::new("git")
        .arg("ls-remote")
        .arg(repo_url)
        .arg(&direct)
        .arg(&peeled)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| RepobinError::SpawnGit {
            action: "ls-remote".to_string(),
            source,
        })?;
    forward_to_stderr(&output.stderr);
    if !output.status.success() {
        return Err(RepobinError::GitFailed {
            action: format!("ls-remote {repo_url} {direct}"),
            status: output.status.code(),
        });
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let mut direct_sha = None;
    let mut peeled_sha = None;
    for line in raw.lines() {
        let mut fields = line.split_whitespace();
        let sha = fields.next().unwrap_or("");
        let refname = fields.next().unwrap_or("");
        if sha.is_empty() {
            continue;
        }
        if refname == peeled {
            peeled_sha = Some(sha.to_string());
        } else if refname == direct {
            direct_sha = Some(sha.to_string());
        }
    }

    peeled_sha.or(direct_sha).ok_or_else(|| RepobinError::TagNotFound {
        tool: tool_name.to_string(),
        repo: repo_url.to_string(),
        tag: tag.to_string(),
    })
}

fn fetch_and_reset(checkout: &Path) -> Result<(), RepobinError> {
    let fetch = Command::new("git")
        .arg("fetch")
        .arg("--depth=1")
        .arg("origin")
        .arg("HEAD")
        .current_dir(checkout)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| RepobinError::SpawnGit {
            action: "fetch".to_string(),
            source,
        })?;
    forward_to_stderr(&fetch.stdout);
    forward_to_stderr(&fetch.stderr);
    if !fetch.status.success() {
        return Err(RepobinError::GitFailed {
            action: "fetch origin HEAD".to_string(),
            status: fetch.status.code(),
        });
    }
    let reset = Command::new("git")
        .arg("reset")
        .arg("--hard")
        .arg("FETCH_HEAD")
        .current_dir(checkout)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| RepobinError::SpawnGit {
            action: "reset".to_string(),
            source,
        })?;
    forward_to_stderr(&reset.stdout);
    forward_to_stderr(&reset.stderr);
    if !reset.status.success() {
        return Err(RepobinError::GitFailed {
            action: "reset --hard FETCH_HEAD".to_string(),
            status: reset.status.code(),
        });
    }
    Ok(())
}

fn forward_to_stderr(buf: &[u8]) {
    if buf.is_empty() {
        return;
    }
    let _ = io::stderr().write_all(buf);
}

fn sha_matches(full_sha: &str, pin: &str) -> bool {
    let (longer, shorter) = if full_sha.len() >= pin.len() {
        (full_sha, pin)
    } else {
        (pin, full_sha)
    };
    longer.starts_with(shorter)
}

fn sha_reachable(checkout: &Path, sha: &str) -> bool {
    Command::new("git")
        .args(["cat-file", "-e"])
        .arg(format!("{sha}^{{commit}}"))
        .current_dir(checkout)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn checkout_sha(checkout: &Path, sha: &str) -> Result<(), RepobinError> {
    let output = Command::new("git")
        .args(["checkout", "--detach", sha])
        .current_dir(checkout)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| RepobinError::SpawnGit {
            action: "checkout".to_string(),
            source,
        })?;
    forward_to_stderr(&output.stdout);
    forward_to_stderr(&output.stderr);
    if !output.status.success() {
        return Err(RepobinError::GitFailed {
            action: format!("checkout --detach {sha}"),
            status: output.status.code(),
        });
    }
    Ok(())
}

fn repo_dir_name(url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let slug = url_slug(url);
    if slug.is_empty() { hex } else { format!("{slug}-{hex}") }
}

fn url_slug(url: &str) -> String {
    let trimmed = url.trim_end_matches('/').trim_end_matches(".git");
    let last = trimmed.rsplit(['/', ':']).next().unwrap_or("");
    last.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(40)
        .collect()
}

fn parse_ttl() -> Duration {
    env::var(TTL_ENV)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(REFRESH_TTL_DEFAULT)
}

#[cfg(test)]
mod tests {
    use super::{EnsureOutcome, RepoCache, repo_dir_name, url_slug};
    use tempfile::TempDir;

    #[test]
    fn bounded_lock_wait_times_out_and_can_be_reacquired_after_release() {
        let dir = TempDir::new().unwrap();
        let holder = super::lock_exclusive_file(dir.path(), "bounded.lock", None).unwrap();
        let started = std::time::Instant::now();
        let result = super::lock_exclusive_file_until(
            dir.path(),
            "bounded.lock",
            |_| {},
            Some(started + std::time::Duration::from_millis(30)),
        );
        match result.unwrap_err() {
            crate::app::RepobinError::AcquireCacheLock { source, .. } => {
                assert_eq!(source.kind(), std::io::ErrorKind::TimedOut)
            }
            other => panic!("expected a timed-out lock, got {other:?}"),
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        drop(holder);
        // A concurrently forking test thread can briefly keep the released
        // open file description alive in a child between fork and exec, so
        // reacquisition must be a bounded wait, not a single instantaneous try.
        assert!(
            super::lock_exclusive_file_until(
                dir.path(),
                "bounded.lock",
                |_| {},
                Some(std::time::Instant::now() + std::time::Duration::from_secs(30)),
            )
            .is_ok()
        );
    }

    #[test]
    fn bounded_lock_wait_survives_transient_duplicate_of_released_lock() {
        // Models a forked child that inherits the lock's open file description
        // and keeps it until exec: dropping the original handle does not
        // release the flock while the duplicate lives.
        let dir = TempDir::new().unwrap();
        let holder = super::lock_exclusive_file(dir.path(), "dup.lock", None).unwrap();
        let inherited = holder.try_clone().unwrap();
        drop(holder);
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(inherited);
        });
        let instant = super::lock_exclusive_file_until(dir.path(), "dup.lock", |_| {}, Some(std::time::Instant::now()));
        assert!(
            instant.is_err(),
            "lock must stay held while a duplicate descriptor lives"
        );
        let result = super::lock_exclusive_file_until(
            dir.path(),
            "dup.lock",
            |_| {},
            Some(std::time::Instant::now() + std::time::Duration::from_secs(30)),
        );
        releaser.join().unwrap();
        assert!(result.is_ok());
    }

    #[test]
    fn slug_uses_last_path_segment_without_git_suffix() {
        assert_eq!(url_slug("https://example.com/spinyfin/mono.git"), "mono");
        assert_eq!(url_slug("git@github.com:spinyfin/mono.git"), "mono");
        assert_eq!(url_slug("https://example.com/spinyfin/mono/"), "mono");
    }

    #[test]
    fn dir_name_includes_slug_and_hash_suffix() {
        let name = repo_dir_name("https://example.com/spinyfin/mono.git");
        assert!(name.starts_with("mono-"));
        assert_eq!(name.len(), "mono-".len() + 16);
    }

    #[test]
    fn for_url_places_checkout_under_repos_dir() {
        let temp = TempDir::new().unwrap();
        let cache = RepoCache::for_url(temp.path(), "https://example.com/spinyfin/mono.git");
        assert!(cache.dir.starts_with(temp.path().join("repos")));
        assert_eq!(cache.checkout, cache.dir.join("checkout"));
    }

    #[test]
    fn lock_excludes_concurrent_lockers() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::{Duration, Instant};

        let temp = TempDir::new().unwrap();
        let cache = RepoCache::for_url(temp.path(), "https://example.com/x.git");
        let path_for_holder = cache.clone();
        let path_for_waiter = cache.clone();

        let (acquired_tx, acquired_rx) = mpsc::channel();
        let hold = Duration::from_millis(150);

        let holder = thread::spawn(move || {
            let lock = path_for_holder.lock().unwrap();
            acquired_tx.send(()).unwrap();
            thread::sleep(hold);
            drop(lock);
        });

        acquired_rx.recv().unwrap();
        let started = Instant::now();
        let _waiter = path_for_waiter.lock().unwrap();
        let elapsed = started.elapsed();

        holder.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(50),
            "second lock returned in {elapsed:?} despite holder still holding"
        );
    }

    #[test]
    fn contended_lock_prints_waiting_notice_before_blocking() {
        use std::io::Write;
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("locks");
        let dir_for_holder = dir.clone();
        let (tx, rx) = mpsc::channel();

        let holder = thread::spawn(move || {
            let guard = super::lock_exclusive_file_with_notice(&dir_for_holder, "build-mono.lock", |_| {}).unwrap();
            tx.send(()).unwrap();
            thread::sleep(Duration::from_millis(120));
            drop(guard);
        });

        rx.recv().unwrap();
        let mut notice = Vec::new();
        let _waiter = super::lock_exclusive_file_with_notice(&dir, "build-mono.lock", |lock_path| {
            let _ = writeln!(
                notice,
                "repobin: waiting for build of //tools/checkleft:checkleft lock at {}",
                lock_path.display()
            );
        })
        .unwrap();
        holder.join().unwrap();

        let text = String::from_utf8(notice).unwrap();
        assert!(
            text.contains("waiting for build of //tools/checkleft:checkleft lock at"),
            "expected contention notice, got: {text:?}"
        );
        assert!(
            text.contains("build-mono.lock"),
            "expected lock path in notice, got: {text:?}"
        );
    }

    #[test]
    fn blocking_flock_does_not_hold_stderr_lock() {
        use std::io;
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("locks");
        let holder_guard = super::lock_exclusive_file(&dir, "stderr-test.lock", None).unwrap();

        let (waiting_tx, waiting_rx) = mpsc::channel();
        let dir_for_waiter = dir.clone();
        let waiter = thread::spawn(move || {
            super::lock_exclusive_file_with_notice(&dir_for_waiter, "stderr-test.lock", |_| {
                let _stderr = io::stderr().lock();
                waiting_tx.send(()).unwrap();
            })
            .unwrap()
        });

        waiting_rx.recv().unwrap();
        // Give the waiter a moment to enter blocking flock; acquiring stderr must not deadlock.
        thread::sleep(Duration::from_millis(30));
        let _stderr = io::stderr().lock();
        drop(_stderr);

        drop(holder_guard);
        let _ = waiter.join().unwrap();
    }

    // Regression test: git fetch/reset output must not leak to stdout.
    // The fix routes all git subprocess output (stdout and stderr) through
    // Stdio::piped() + forward_to_stderr(), so no git fd inherits the parent's
    // stdout. This test exercises the full clone → fetch → reset path using a
    // local bare repo so no network access is needed.
    #[test]
    fn ensure_up_to_date_routes_git_output_through_stderr() {
        use std::process::Command;

        let temp = TempDir::new().unwrap();
        let remote = temp.path().join("remote.git");
        let work = temp.path().join("work");

        // Create a bare remote repo and an initial commit.
        crate::test_git::init_bare_repo_with_branch(&remote, "main");
        Command::new("git")
            .args(["clone"])
            .arg(&remote)
            .arg(&work)
            .output()
            .unwrap();
        Command::new("git")
            .args(["-c", "user.email=t@t.com", "-c", "user.name=T"])
            .args(["commit", "--allow-empty", "-m", "initial"])
            .current_dir(&work)
            .output()
            .unwrap();
        Command::new("git")
            .args(["push", "origin", "HEAD:main"])
            .current_dir(&work)
            .output()
            .unwrap();

        // Clone into the cache.
        let cache_root = temp.path().join("cache");
        let url = format!("file://{}", remote.display());
        let cache = RepoCache::for_url(&cache_root, &url);
        let lock = cache.lock().unwrap();
        let outcome = lock.ensure_up_to_date().unwrap();
        assert!(
            matches!(outcome, EnsureOutcome::Cloned { .. }),
            "expected Cloned on first call, got {outcome:?}"
        );

        // Advance the remote with a new commit.
        std::fs::write(work.join("file.txt"), "world").unwrap();
        Command::new("git")
            .args(["-c", "user.email=t@t.com", "-c", "user.name=T"])
            .args(["add", "."])
            .current_dir(&work)
            .output()
            .unwrap();
        Command::new("git")
            .args(["-c", "user.email=t@t.com", "-c", "user.name=T"])
            .args(["commit", "-m", "update"])
            .current_dir(&work)
            .output()
            .unwrap();
        Command::new("git")
            .args(["push", "origin", "HEAD:main"])
            .current_dir(&work)
            .output()
            .unwrap();

        // Remove the fetch stamp so ensure_up_to_date skips the TTL cache and
        // actually calls ls-remote + fetch_and_reset.
        let stamp = lock.cache().dir.join("fetch_stamp");
        std::fs::remove_file(&stamp).ok();

        let outcome = lock.ensure_up_to_date().unwrap();
        assert!(
            matches!(outcome, EnsureOutcome::Updated { .. }),
            "expected Updated after remote advanced, got {outcome:?}"
        );
    }

    fn make_remote_with_commits(temp: &TempDir) -> (std::path::PathBuf, Vec<String>) {
        use std::process::Command;

        let remote = temp.path().join("remote.git");
        let work = temp.path().join("work");

        crate::test_git::init_bare_repo_with_branch(&remote, "main");
        Command::new("git")
            .args(["clone"])
            .arg(&remote)
            .arg(&work)
            .output()
            .unwrap();

        let mut shas = Vec::new();
        for (i, msg) in ["commit-a", "commit-b", "commit-c"].iter().enumerate() {
            std::fs::write(work.join(format!("file{i}.txt")), msg).unwrap();
            Command::new("git")
                .args(["-c", "user.email=t@t.com", "-c", "user.name=T"])
                .args(["add", "."])
                .current_dir(&work)
                .output()
                .unwrap();
            Command::new("git")
                .args(["-c", "user.email=t@t.com", "-c", "user.name=T"])
                .args(["commit", "-m", msg])
                .current_dir(&work)
                .output()
                .unwrap();
            let sha_out = Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&work)
                .output()
                .unwrap();
            shas.push(String::from_utf8_lossy(&sha_out.stdout).trim().to_string());
            Command::new("git")
                .args(["push", "origin", "HEAD:main"])
                .current_dir(&work)
                .output()
                .unwrap();
        }
        (remote, shas)
    }

    #[test]
    fn pinned_sha_checkout_is_distinct_from_head_checkout() {
        let temp = TempDir::new().unwrap();
        let (remote, shas) = make_remote_with_commits(&temp);

        let cache_root = temp.path().join("cache");
        let url = format!("file://{}", remote.display());
        let cache = RepoCache::for_url(&cache_root, &url);

        // HEAD checkout (floating).
        let lock = cache.lock().unwrap();
        let head_outcome = lock.ensure_up_to_date().unwrap();
        assert!(matches!(head_outcome, EnsureOutcome::Cloned { .. }));
        let head_checkout = lock.cache().checkout.clone();

        // Pinned checkout at sha[0].
        let pin_outcome = lock
            .ensure_at_sha(&shas[0], "mytool", std::path::Path::new("test.yaml"))
            .unwrap();
        assert!(
            matches!(pin_outcome, EnsureOutcome::Pinned { .. }),
            "expected Pinned, got {pin_outcome:?}"
        );
        let pinned_checkout = lock.cache().pinned_checkout_dir();

        // The two checkouts must be at different paths (distinct cache slots).
        assert_ne!(
            head_checkout, pinned_checkout,
            "pinned and HEAD checkouts must be separate"
        );

        // Pinned checkout must be at sha[0].
        let pinned_sha = super::read_head(&pinned_checkout).unwrap();
        assert!(
            super::sha_matches(&pinned_sha, &shas[0]),
            "pinned checkout should be at sha[0]={}, got {pinned_sha}",
            shas[0]
        );
    }

    // Acceptance test: pinned → unpinned → pinned-different-SHA yields right binary each time.
    #[test]
    fn pinned_then_unpinned_then_pinned_different_sha() {
        let temp = TempDir::new().unwrap();
        let (remote, shas) = make_remote_with_commits(&temp);

        let cache_root = temp.path().join("cache");
        let url = format!("file://{}", remote.display());
        let cache = RepoCache::for_url(&cache_root, &url);

        let dummy_yaml = std::path::Path::new("repobin.yaml");

        // 1. Pin to sha[0].
        let lock = cache.clone().lock().unwrap();
        let outcome = lock.ensure_at_sha(&shas[0], "mytool", dummy_yaml).unwrap();
        assert!(matches!(outcome, EnsureOutcome::Pinned { .. }));
        let pinned_sha = super::read_head(&lock.cache().pinned_checkout_dir()).unwrap();
        assert!(
            super::sha_matches(&pinned_sha, &shas[0]),
            "step 1: expected sha[0]={}, got {pinned_sha}",
            shas[0]
        );
        drop(lock);

        // 2. Floating HEAD (sha[2] is HEAD after all 3 pushes).
        let lock = cache.clone().lock().unwrap();
        let stamp = lock.cache().dir.join("fetch_stamp");
        let _ = std::fs::remove_file(&stamp);
        let outcome = lock.ensure_up_to_date().unwrap();
        assert!(
            matches!(
                outcome,
                EnsureOutcome::Cloned { .. } | EnsureOutcome::Cached { .. } | EnsureOutcome::Updated { .. }
            ),
            "unexpected outcome: {outcome:?}"
        );
        let head_sha = super::read_head(&lock.cache().checkout).unwrap();
        assert!(
            super::sha_matches(&head_sha, &shas[2]),
            "step 2: expected sha[2]={}, got {head_sha}",
            shas[2]
        );
        drop(lock);

        // 3. Pin to sha[1].
        let lock = cache.clone().lock().unwrap();
        let outcome = lock.ensure_at_sha(&shas[1], "mytool", dummy_yaml).unwrap();
        assert!(matches!(outcome, EnsureOutcome::Pinned { .. }));
        let pinned_sha = super::read_head(&lock.cache().pinned_checkout_dir()).unwrap();
        assert!(
            super::sha_matches(&pinned_sha, &shas[1]),
            "step 3: expected sha[1]={}, got {pinned_sha}",
            shas[1]
        );

        // HEAD checkout must still be at sha[2].
        let head_sha_final = super::read_head(&lock.cache().checkout).unwrap();
        assert!(
            super::sha_matches(&head_sha_final, &shas[2]),
            "head checkout should still be sha[2]={}, got {head_sha_final}",
            shas[2]
        );
    }

    fn push_tag(remote: &std::path::Path, tag: &str, sha: &str, annotated: bool) {
        use std::process::Command;

        let temp = TempDir::new().unwrap();
        let work = temp.path().join("tagwork");
        Command::new("git")
            .args(["clone"])
            .arg(remote)
            .arg(&work)
            .output()
            .unwrap();
        if annotated {
            Command::new("git")
                .args(["-c", "user.email=t@t.com", "-c", "user.name=T"])
                .args(["tag", "-a", tag, "-m", "release", sha])
                .current_dir(&work)
                .output()
                .unwrap();
        } else {
            Command::new("git")
                .args(["tag", tag, sha])
                .current_dir(&work)
                .output()
                .unwrap();
        }
        Command::new("git")
            .args(["push", "origin", &format!("refs/tags/{tag}")])
            .current_dir(&work)
            .output()
            .unwrap();
        // Keep `temp` alive until the push completes.
        drop(temp);
    }

    #[test]
    fn resolve_tag_returns_commit_for_lightweight_tag() {
        let temp = TempDir::new().unwrap();
        let (remote, shas) = make_remote_with_commits(&temp);
        push_tag(&remote, "checkleft-v1", &shas[1], false);

        let url = format!("file://{}", remote.display());
        let resolved = super::resolve_tag("checkleft", &url, "checkleft-v1").expect("resolve");
        assert_eq!(resolved, shas[1], "lightweight tag should resolve to its commit");
    }

    #[test]
    fn resolve_tag_returns_peeled_commit_for_annotated_tag() {
        let temp = TempDir::new().unwrap();
        let (remote, shas) = make_remote_with_commits(&temp);
        push_tag(&remote, "checkleft-v2", &shas[2], true);

        let url = format!("file://{}", remote.display());
        let resolved = super::resolve_tag("checkleft", &url, "checkleft-v2").expect("resolve");
        assert_eq!(
            resolved, shas[2],
            "annotated tag must resolve to the peeled commit, not the tag object"
        );
    }

    #[test]
    fn resolve_tag_missing_tag_errors_clearly() {
        let temp = TempDir::new().unwrap();
        let (remote, _) = make_remote_with_commits(&temp);
        let url = format!("file://{}", remote.display());
        let err = super::resolve_tag("checkleft", &url, "checkleft-v-nope").expect_err("missing tag");
        match err {
            crate::app::RepobinError::TagNotFound { tool, tag, .. } => {
                assert_eq!(tool, "checkleft");
                assert_eq!(tag, "checkleft-v-nope");
            }
            other => panic!("expected TagNotFound, got {other:?}"),
        }
    }

    #[test]
    fn ensure_at_commit_checks_out_resolved_sha_in_per_sha_slot() {
        let temp = TempDir::new().unwrap();
        let (remote, shas) = make_remote_with_commits(&temp);
        let cache_root = temp.path().join("cache");
        let url = format!("file://{}", remote.display());
        let cache = RepoCache::for_url(&cache_root, &url);

        let lock = cache.lock().unwrap();
        let outcome = lock
            .ensure_at_commit(&shas[0], "checkleft", std::path::Path::new("REPOBIN.lock"))
            .unwrap();
        assert!(matches!(outcome, EnsureOutcome::Pinned { .. }));

        let checkout = lock.cache().commit_checkout_dir(&shas[0]);
        let head = super::read_head(&checkout).unwrap();
        assert!(super::sha_matches(&head, &shas[0]), "expected {}, got {head}", shas[0]);
        // Slot is keyed by SHA, distinct from the floating-HEAD checkout.
        assert_ne!(checkout, lock.cache().checkout);
        assert!(checkout.to_string_lossy().contains(&shas[0]));
    }

    #[test]
    fn invalid_sha_returns_unreachable_error() {
        let temp = TempDir::new().unwrap();
        let (remote, _) = make_remote_with_commits(&temp);

        let cache_root = temp.path().join("cache");
        let url = format!("file://{}", remote.display());
        let cache = RepoCache::for_url(&cache_root, &url);

        let lock = cache.lock().unwrap();
        let result = lock.ensure_at_sha(
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            "mytool",
            std::path::Path::new("repobin.yaml"),
        );
        assert!(
            matches!(result, Err(crate::app::RepobinError::PinnedShaUnreachable { .. })),
            "expected PinnedShaUnreachable, got {result:?}"
        );
    }
}
