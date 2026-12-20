//! How a local launch locates the CLI it will actually exec.
//!
//! Host capability probing uses the same lookup so availability cannot drift
//! from launch: a PATH copy of a bundled runtime is never treated as present,
//! and an env-var override is authoritative when set.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// How this driver locates the binary a local launch will exec.
#[derive(Clone, Copy, Debug)]
pub enum LocalBinaryLookup {
    /// Search the pane login shell PATH for this name. Never an absolute path.
    Path(&'static str),
    /// Honour `env` if set (authoritative: missing or non-executable reports
    /// unavailable, with no PATH fallback), otherwise PATH for `binary`.
    OverrideThenPath { binary: &'static str, env: &'static str },
    /// Engine-owned bundled binary. `resolve` is the same function launch uses.
    /// Never PATH: a PATH copy would not be launched.
    Bundled { resolve: fn() -> Option<PathBuf> },
}

impl PartialEq for LocalBinaryLookup {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Path(left), Self::Path(right)) => left == right,
            (
                Self::OverrideThenPath {
                    binary: left_binary,
                    env: left_env,
                },
                Self::OverrideThenPath {
                    binary: right_binary,
                    env: right_env,
                },
            ) => left_binary == right_binary && left_env == right_env,
            (Self::Bundled { resolve: left }, Self::Bundled { resolve: right }) => std::ptr::fn_addr_eq(left, right),
            _ => false,
        }
    }
}

impl Eq for LocalBinaryLookup {}

impl LocalBinaryLookup {
    /// PATH token a pane command execs. Bundled lookups spawn the resolved path.
    pub fn path_spawn_token(self) -> Option<&'static str> {
        match self {
            Self::Path(binary) | Self::OverrideThenPath { binary, .. } => Some(binary),
            Self::Bundled { .. } => None,
        }
    }

    /// Absolute host path launch copies or execs, using `which` for PATH names.
    pub fn host_path(self, which: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
        match self {
            Self::Path(binary) => which(binary),
            Self::OverrideThenPath { binary, env } => match std::env::var_os(env).filter(|v| !v.is_empty()) {
                Some(path) => Some(PathBuf::from(path)),
                None => which(binary),
            },
            Self::Bundled { resolve } => resolve(),
        }
    }

    /// Whether a local launch can exec this binary.
    ///
    /// `on_path` is the pane-login-shell `command -v` probe. Bundled lookups
    /// never call it, and a set override never falls through to it.
    pub fn is_available(self, on_path: impl Fn(&str) -> bool) -> bool {
        self.is_available_with(on_path, is_executable_file)
    }

    /// Test seam for the executable-file predicate. Override env is read from
    /// the process; prefer [`Self::is_available_with_env`] in tests.
    pub fn is_available_with(self, on_path: impl Fn(&str) -> bool, executable: impl Fn(&Path) -> bool) -> bool {
        self.is_available_with_env(on_path, executable, |key| {
            std::env::var_os(key).filter(|v| !v.is_empty())
        })
    }

    /// Probe availability with an injected env lookup so tests need no process env.
    pub fn is_available_with_env(
        self,
        on_path: impl Fn(&str) -> bool,
        executable: impl Fn(&Path) -> bool,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> bool {
        self.resolve_with(on_path, executable, env).is_some()
    }

    fn resolve_with(
        self,
        on_path: impl Fn(&str) -> bool,
        executable: impl Fn(&Path) -> bool,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Option<PathBuf> {
        match self {
            Self::Path(binary) => on_path(binary).then(|| PathBuf::from(binary)),
            Self::OverrideThenPath { binary, env: key } => match env(key).filter(|v| !v.is_empty()) {
                Some(path) => {
                    let path = PathBuf::from(path);
                    executable(&path).then_some(path)
                }
                None => on_path(binary).then(|| PathBuf::from(binary)),
            },
            Self::Bundled { resolve } => resolve().filter(|path| executable(path)),
        }
    }
}

/// True when `path` is a regular file with at least one execute bit.
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn write_exec(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn path_lookup_never_treats_an_absolute_override_as_present() {
        let lookup = LocalBinaryLookup::Path("opencode");
        assert!(!lookup.is_available_with(|_| false, |_| true));
        assert!(lookup.is_available_with(|name| name == "opencode", |_| true));
    }

    #[test]
    fn bundled_binary_present_is_available_without_path() {
        let lookup = LocalBinaryLookup::Bundled {
            resolve: || Some(PathBuf::from("/bundled/opencode")),
        };
        assert!(lookup.is_available_with(|_| false, |path| path == Path::new("/bundled/opencode")));
    }

    #[test]
    fn bundled_binary_missing_is_unavailable_even_when_path_has_a_copy() {
        let lookup = LocalBinaryLookup::Bundled { resolve: || None };
        assert!(!lookup.is_available_with(|_| true, |_| true));
    }

    #[test]
    fn bundled_non_executable_file_is_unavailable() {
        let lookup = LocalBinaryLookup::Bundled {
            resolve: || Some(PathBuf::from("/bundled/opencode")),
        };
        assert!(!lookup.is_available_with(|_| true, |_| false));
    }

    #[test]
    fn override_is_authoritative_when_set() {
        let tmp = tempfile::tempdir().unwrap();
        let binary = write_exec(tmp.path(), "agy");
        let lookup = LocalBinaryLookup::OverrideThenPath {
            binary: "agy",
            env: "BOSS_AGY_BIN",
        };
        let env_path = binary.clone();
        assert!(lookup.is_available_with_env(|_| false, is_executable_file, |_| Some(env_path.clone().into())));
    }

    #[test]
    fn missing_or_non_executable_override_does_not_fall_back_to_path() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing-agy");
        let non_exec = tmp.path().join("agy-non-exec");
        fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
        let lookup = LocalBinaryLookup::OverrideThenPath {
            binary: "agy",
            env: "BOSS_AGY_BIN",
        };
        for bad in [&missing, &non_exec] {
            let env_path = bad.clone();
            assert!(
                !lookup.is_available_with_env(|_| true, is_executable_file, |_| Some(env_path.clone().into())),
                "bad={}",
                bad.display()
            );
        }
    }

    #[test]
    fn override_falls_back_to_path_when_env_is_unset() {
        let lookup = LocalBinaryLookup::OverrideThenPath {
            binary: "agy",
            env: "BOSS_AGY_BIN",
        };
        assert!(lookup.is_available_with_env(|name| name == "agy", |_| true, |_| None));
        assert!(!lookup.is_available_with_env(|_| false, |_| true, |_| None));
    }

    #[test]
    fn bundled_equality_compares_resolver_identity() {
        fn left() -> Option<PathBuf> {
            Some(PathBuf::from("/same"))
        }
        fn right() -> Option<PathBuf> {
            Some(PathBuf::from("/same"))
        }
        assert_eq!(
            LocalBinaryLookup::Bundled { resolve: left },
            LocalBinaryLookup::Bundled { resolve: left }
        );
        assert_ne!(
            LocalBinaryLookup::Bundled { resolve: left },
            LocalBinaryLookup::Bundled { resolve: right }
        );
    }

    #[test]
    fn is_executable_file_rejects_missing_and_non_exec() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        assert!(!is_executable_file(&missing));
        let file = tmp.path().join("file");
        fs::write(&file, "x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable_file(&file));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable_file(&file));
        assert!(!is_executable_file(tmp.path()));
    }
}
