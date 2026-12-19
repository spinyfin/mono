//! How a local launch locates the CLI it will actually exec.
//!
//! Host capability probing uses the same lookup so availability cannot drift
//! from launch: a PATH copy of a bundled runtime is never treated as present,
//! and an env-var override is authoritative when set.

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
            (Self::Bundled { resolve: left }, Self::Bundled { resolve: right }) => left() == right(),
            _ => false,
        }
    }
}

impl Eq for LocalBinaryLookup {}

impl LocalBinaryLookup {
    /// Whether a local launch can exec this binary.
    ///
    /// `on_path` is the pane-login-shell `command -v` probe. Bundled lookups
    /// never call it, and a set override never falls through to it.
    pub fn is_available(self, on_path: impl Fn(&str) -> bool) -> bool {
        self.is_available_with(on_path, is_executable_file)
    }

    /// Test seam for the executable-file predicate.
    pub fn is_available_with(self, on_path: impl Fn(&str) -> bool, executable: impl Fn(&Path) -> bool) -> bool {
        match self {
            Self::Path(binary) => on_path(binary),
            Self::OverrideThenPath { binary, env } => match std::env::var_os(env).filter(|v| !v.is_empty()) {
                Some(path) => executable(Path::new(&path)),
                None => on_path(binary),
            },
            Self::Bundled { resolve } => resolve().is_some_and(|path| executable(&path)),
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
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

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
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let prior = std::env::var_os("BOSS_AGY_BIN");
        unsafe { std::env::set_var("BOSS_AGY_BIN", &binary) };
        let lookup = LocalBinaryLookup::OverrideThenPath {
            binary: "agy",
            env: "BOSS_AGY_BIN",
        };
        assert!(lookup.is_available(|_| false));
        match prior {
            Some(value) => unsafe { std::env::set_var("BOSS_AGY_BIN", value) },
            None => unsafe { std::env::remove_var("BOSS_AGY_BIN") },
        }
    }

    #[test]
    fn missing_or_non_executable_override_does_not_fall_back_to_path() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing-agy");
        let non_exec = tmp.path().join("agy-non-exec");
        fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let prior = std::env::var_os("BOSS_AGY_BIN");
        let lookup = LocalBinaryLookup::OverrideThenPath {
            binary: "agy",
            env: "BOSS_AGY_BIN",
        };
        for bad in [&missing, &non_exec] {
            unsafe { std::env::set_var("BOSS_AGY_BIN", bad) };
            assert!(!lookup.is_available(|_| true), "bad={}", bad.display());
        }
        match prior {
            Some(value) => unsafe { std::env::set_var("BOSS_AGY_BIN", value) },
            None => unsafe { std::env::remove_var("BOSS_AGY_BIN") },
        }
    }

    #[test]
    fn override_falls_back_to_path_when_env_is_unset() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let prior = std::env::var_os("BOSS_AGY_BIN");
        unsafe { std::env::remove_var("BOSS_AGY_BIN") };
        let lookup = LocalBinaryLookup::OverrideThenPath {
            binary: "agy",
            env: "BOSS_AGY_BIN",
        };
        assert!(lookup.is_available(|name| name == "agy"));
        assert!(!lookup.is_available(|_| false));
        match prior {
            Some(value) => unsafe { std::env::set_var("BOSS_AGY_BIN", value) },
            None => unsafe { std::env::remove_var("BOSS_AGY_BIN") },
        }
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
