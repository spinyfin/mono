//! Instance identity, isolated directory layout, and shared operator memory
//! linking.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use boss_protocol::MAIN_COORDINATOR_INSTANCE_ID;

/// Detached tmux session name of the `main` coordinator, and the prefix of
/// every secondary instance's session name.
pub const COORDINATOR_SESSION_NAME: &str = "boss-coordinator";

/// Prefix for per-device remote ACP coordinator instance ids.
pub const DEVICE_INSTANCE_PREFIX: &str = "device:";

/// Directory under `<state_root>` holding isolated per-device coordinator homes.
pub const COORDINATOR_INSTANCES_DIR_NAME: &str = "coordinator-instances";

/// Directory under `<state_root>` holding coordinator host sockets.
const HOST_SOCKET_DIR_NAME: &str = "chat";

/// Maximum length accepted for the `<device_id>` suffix of `device:<device_id>`.
const MAX_DEVICE_ID_LEN: usize = 128;

/// Validated identity of an interactive coordinator instance.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CoordinatorInstanceId {
    /// Primary desktop coordinator (`boss-coordinator`).
    Main,
    /// Dedicated remote ACP coordinator for a paired device (`device:<device_id>`).
    Device(String),
}

impl CoordinatorInstanceId {
    /// Accepts only ASCII alphanumerics, `-` and `_` (paired device ids are
    /// `dev_<random>`), so an id can never contain a path or metadata-key
    /// separator.
    pub fn device(device_id: impl Into<String>) -> Result<Self> {
        let device_id = device_id.into();
        if device_id.is_empty()
            || device_id.len() > MAX_DEVICE_ID_LEN
            || !device_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid coordinator device_id: {device_id:?}");
        }
        Ok(Self::Device(device_id))
    }

    pub fn parse(raw: &str) -> Result<Self> {
        if raw == MAIN_COORDINATOR_INSTANCE_ID {
            return Ok(Self::Main);
        }
        if let Some(device_id) = raw.strip_prefix(DEVICE_INSTANCE_PREFIX) {
            return Self::device(device_id);
        }
        bail!("invalid coordinator instance_id: {raw:?} (expected \"main\" or \"device:<device_id>\")");
    }

    pub fn is_main(&self) -> bool {
        matches!(self, Self::Main)
    }

    pub fn as_id_string(&self) -> String {
        match self {
            Self::Main => MAIN_COORDINATOR_INSTANCE_ID.to_owned(),
            Self::Device(device_id) => format!("{DEVICE_INSTANCE_PREFIX}{device_id}"),
        }
    }

    /// Collision-resistant, filesystem- and tmux-safe directory/session slug
    /// for a device instance (`dev_<10 hex>`).
    pub fn device_slug(device_id: &str) -> String {
        let digest = Sha256::digest(device_id.as_bytes());
        let hex: String = digest.iter().take(5).map(|b| format!("{b:02x}")).collect();
        format!("dev_{hex}")
    }

    /// Detached tmux session name hosting this instance.
    pub fn session_name(&self) -> String {
        match self {
            Self::Main => COORDINATOR_SESSION_NAME.to_owned(),
            Self::Device(device_id) => format!("{COORDINATOR_SESSION_NAME}-{}", Self::device_slug(device_id)),
        }
    }

    /// Resolve isolated working directory, host socket, and generation store
    /// paths for this instance.
    pub fn resolve_paths(&self, state_root: &Path, main_working_directory: &Path) -> CoordinatorInstancePaths {
        match self {
            Self::Main => CoordinatorInstancePaths::builder()
                .instance_id(self.clone())
                .session_name(COORDINATOR_SESSION_NAME)
                .working_directory(main_working_directory.to_path_buf())
                .main_working_directory(main_working_directory.to_path_buf())
                .build(),
            Self::Device(device_id) => {
                let instance_dir = state_root
                    .join(COORDINATOR_INSTANCES_DIR_NAME)
                    .join(Self::device_slug(device_id));
                CoordinatorInstancePaths::builder()
                    .instance_id(self.clone())
                    .session_name(self.session_name())
                    .working_directory(instance_dir.join("session"))
                    // Beside main's `chat/host.sock`, not under the instance
                    // directory: Unix socket paths are limited to 103 bytes.
                    .host_socket_path(
                        state_root
                            .join(HOST_SOCKET_DIR_NAME)
                            .join(format!("{}.sock", Self::device_slug(device_id))),
                    )
                    .generation_store_root(instance_dir.join("coordinator-chat"))
                    .main_working_directory(main_working_directory.to_path_buf())
                    .build()
            }
        }
    }
}

impl std::fmt::Display for CoordinatorInstanceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.as_id_string())
    }
}

/// Resolved filesystem and tmux identity for one coordinator instance.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorInstancePaths {
    pub instance_id: CoordinatorInstanceId,
    pub session_name: String,
    pub working_directory: PathBuf,
    /// `None` for `main` (derived beside `tmux.sock` as before).
    pub host_socket_path: Option<PathBuf>,
    /// `None` for `main` (derived beside `tmux.sock` as before).
    pub generation_store_root: Option<PathBuf>,
    pub main_working_directory: PathBuf,
}

/// Ensure a secondary coordinator instance's Claude project-memory path
/// (`<claude_home>/projects/<encoded-secondary>/memory`) is a symlink pointing
/// to the canonical `main` memory directory
/// (`<claude_home>/projects/<encoded-main>/memory`).
///
/// Creates the canonical `main` memory directory if it does not yet exist so
/// the symlink target is always valid. Refuses to replace a non-empty real
/// directory or regular file rather than risking silent memory loss.
/// Returns the canonical `main` memory directory path.
pub fn ensure_shared_memory_link(
    claude_home: &Path,
    main_working_directory: &Path,
    secondary_working_directory: &Path,
) -> Result<PathBuf> {
    let canonical = boss_engine_coordinator_prompt::coordinator_memory_directory(claude_home, main_working_directory);
    fs::create_dir_all(&canonical).with_context(|| {
        format!(
            "creating canonical coordinator memory directory {}",
            canonical.display()
        )
    })?;
    if main_working_directory == secondary_working_directory {
        return Ok(canonical);
    }

    let link = boss_engine_coordinator_prompt::coordinator_memory_directory(claude_home, secondary_working_directory);
    if link == canonical {
        return Ok(canonical);
    }
    let parent = link
        .parent()
        .ok_or_else(|| anyhow::anyhow!("secondary memory path {} has no parent", link.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("creating secondary Claude project dir {}", parent.display()))?;

    match fs::symlink_metadata(&link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if fs::read_link(&link).ok().as_deref() == Some(canonical.as_path()) {
                return Ok(canonical);
            }
            fs::remove_file(&link).with_context(|| format!("removing stale memory symlink {}", link.display()))?;
        }
        Ok(meta) if meta.is_dir() => {
            let mut entries =
                fs::read_dir(&link).with_context(|| format!("reading existing memory dir {}", link.display()))?;
            if entries.next().is_some() {
                bail!(
                    "refusing to replace non-empty secondary coordinator memory directory {} with symlink to {}",
                    link.display(),
                    canonical.display()
                );
            }
            fs::remove_dir(&link).with_context(|| format!("removing empty memory dir {}", link.display()))?;
        }
        Ok(_) => {
            bail!(
                "refusing to replace non-directory path {} with symlink to {}",
                link.display(),
                canonical.display()
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("inspecting secondary memory path {}", link.display()));
        }
    }

    std::os::unix::fs::symlink(&canonical, &link).with_context(|| {
        format!(
            "symlinking secondary coordinator memory {} -> {}",
            link.display(),
            canonical.display()
        )
    })?;
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_id_validates_and_isolates_paths() {
        assert_eq!(
            CoordinatorInstanceId::parse("main").unwrap(),
            CoordinatorInstanceId::Main
        );
        assert_eq!(CoordinatorInstanceId::Main.session_name(), "boss-coordinator");
        assert!(CoordinatorInstanceId::parse("").is_err());
        assert!(CoordinatorInstanceId::parse("other").is_err());
        assert!(CoordinatorInstanceId::parse("device:").is_err());
        assert!(CoordinatorInstanceId::parse("device:bad id").is_err());

        let a = CoordinatorInstanceId::parse("device:iphone-1").unwrap();
        let b = CoordinatorInstanceId::parse("device:iphone-2").unwrap();
        assert_ne!(a.session_name(), b.session_name());
        assert_ne!(a.session_name(), CoordinatorInstanceId::Main.session_name());

        let state = Path::new("/tmp/boss-state");
        let main_dir = state.join("boss-session");
        let paths_a = a.resolve_paths(state, &main_dir);
        let paths_b = b.resolve_paths(state, &main_dir);
        assert!(
            paths_a
                .working_directory
                .starts_with(state.join("coordinator-instances"))
        );
        assert!(paths_a.working_directory.ends_with("session"));
        assert_ne!(paths_a.working_directory, paths_b.working_directory);
        assert_ne!(paths_a.working_directory, main_dir);
        assert_ne!(paths_a.host_socket_path, paths_b.host_socket_path);
        assert_ne!(paths_a.generation_store_root, paths_b.generation_store_root);
        // Ensure private input homes derived via with_extension stay isolated.
        assert_ne!(
            paths_a.working_directory.with_extension("coordinator-input"),
            paths_b.working_directory.with_extension("coordinator-input")
        );
        for unsafe_id in ["../../etc", "x.y", "x%", "a/b", "a:b", "é"] {
            assert!(CoordinatorInstanceId::device(unsafe_id).is_err(), "{unsafe_id}");
        }
    }

    #[test]
    fn device_host_socket_fits_the_unix_limit_for_long_usernames() {
        // Same length as a production state root under a 32-character username.
        let state = Path::new("/Users/a-thirty-two-character-username1/Library/Application Support/Demo");
        let paths = CoordinatorInstanceId::device("iphone")
            .unwrap()
            .resolve_paths(state, &state.join("boss-session"));
        let socket = paths.host_socket_path.unwrap();
        assert!(socket.as_os_str().len() <= 103, "{}", socket.display());
    }

    #[test]
    fn shared_memory_link_symlinks_secondary_and_protects_non_empty_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_home = tmp.path().join("claude");
        let main_dir = tmp.path().join("boss-session");
        let secondary_dir = tmp.path().join("coordinator-instances/dev_abc/session");

        let canonical = ensure_shared_memory_link(&claude_home, &main_dir, &secondary_dir).unwrap();
        assert!(canonical.is_dir());
        std::fs::write(canonical.join("MEMORY.md"), "operator preference").unwrap();

        let link = boss_engine_coordinator_prompt::coordinator_memory_directory(&claude_home, &secondary_dir);
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), canonical);
        assert_eq!(
            std::fs::read_to_string(link.join("MEMORY.md")).unwrap(),
            "operator preference"
        );

        // Idempotent repeat call keeps the symlink intact.
        assert_eq!(
            ensure_shared_memory_link(&claude_home, &main_dir, &secondary_dir).unwrap(),
            canonical
        );

        // A stale symlink pointing elsewhere is repaired.
        let stale_target = tmp.path().join("old-memory");
        std::fs::create_dir_all(&stale_target).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&stale_target, &link).unwrap();
        ensure_shared_memory_link(&claude_home, &main_dir, &secondary_dir).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), canonical);

        // A non-empty real directory is never deleted.
        let third_dir = tmp.path().join("coordinator-instances/dev_xyz/session");
        let third_mem = boss_engine_coordinator_prompt::coordinator_memory_directory(&claude_home, &third_dir);
        std::fs::create_dir_all(&third_mem).unwrap();
        std::fs::write(third_mem.join("keep.md"), "precious").unwrap();
        let err = ensure_shared_memory_link(&claude_home, &main_dir, &third_dir).unwrap_err();
        assert!(err.to_string().contains("non-empty"), "{err:#}");
        assert_eq!(std::fs::read_to_string(third_mem.join("keep.md")).unwrap(), "precious");
    }
}
