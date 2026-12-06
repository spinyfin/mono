//! Shared discovery and parsing for repobin's `repobin.yaml` defaults file.
//!
//! Both `repobin` itself and `boss-engine-worker-bin` need to answer the same
//! question: given a `repobin` executable and host `PATH`/`HOME`, which
//! `repobin.yaml` (if any) will default-mode dispatch load, and which peer
//! install directory did it come from? Keeping the enumeration and first-match
//! selection rule here prevents the two callers from diverging.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULTS_FILE_NAME: &str = "repobin.yaml";
pub const SUPPORTED_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DefaultsConfig {
    pub version: u32,
    #[serde(default)]
    pub tools: BTreeMap<String, DefaultsTool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DefaultsTool {
    pub repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LoadedDefaults {
    pub path: PathBuf,
    pub config: DefaultsConfig,
    /// When `repobin.yaml` was discovered in a peer install directory on
    /// `PATH` or under `~/bin` / `~/.local/bin` rather than beside the
    /// running `repobin` executable, holds that peer directory.
    pub peer_dir: Option<PathBuf>,
}

#[derive(Debug)]
pub enum DefaultsError {
    UnsupportedVersion { version: u32 },
    Invalid(String),
    Read { path: PathBuf, source: std::io::Error },
    Parse { path: PathBuf, source: serde_yaml::Error },
    Serialize { path: PathBuf, source: serde_yaml::Error },
    Write { path: PathBuf, source: std::io::Error },
}

impl DefaultsConfig {
    pub fn empty() -> Self {
        Self {
            version: SUPPORTED_VERSION,
            tools: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<(), DefaultsError> {
        if self.version != SUPPORTED_VERSION {
            return Err(DefaultsError::UnsupportedVersion { version: self.version });
        }
        for (name, tool) in &self.tools {
            if tool.repo.trim().is_empty() {
                return Err(DefaultsError::Invalid(format!(
                    "tool `{name}` must declare a non-empty repo URL"
                )));
            }
            if let Some(sha) = &tool.sha {
                let sha = sha.trim();
                if sha.is_empty() || sha.len() > 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(DefaultsError::Invalid(format!(
                        "tool `{name}` has an invalid sha `{sha}` — must be a hex string of 1–40 characters"
                    )));
                }
            }
        }
        Ok(())
    }
}

pub fn defaults_path(repobin_exe: &Path) -> PathBuf {
    repobin_exe
        .parent()
        .map(|parent| parent.join(DEFAULTS_FILE_NAME))
        .unwrap_or_else(|| PathBuf::from(DEFAULTS_FILE_NAME))
}

/// Candidate directories scanned when `<repobin_exe_dir>/repobin.yaml` does
/// not exist: every entry on `PATH` followed by `~/bin` and `~/.local/bin`
/// (which macOS GUI `launchd` `PATH` omits).
pub fn candidate_default_dirs(path_var: Option<&OsStr>, home_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = path_var
        .map(|raw| std::env::split_paths(raw).collect())
        .unwrap_or_default();
    if let Some(home) = home_dir {
        dirs.push(home.join("bin"));
        dirs.push(home.join(".local/bin"));
    }
    dirs
}

pub fn load_defaults_at(path: &Path) -> Result<Option<LoadedDefaults>, DefaultsError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(DefaultsError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let config: DefaultsConfig = serde_yaml::from_str(&raw).map_err(|source| DefaultsError::Parse {
        path: path.to_path_buf(),
        source,
    })?;
    config.validate()?;
    Ok(Some(LoadedDefaults {
        path: path.to_path_buf(),
        config,
        peer_dir: None,
    }))
}

/// Resolve default-mode configuration from `<repobin_exe_dir>/repobin.yaml`,
/// falling back to the FIRST candidate directory on `PATH` (or standard user
/// install locations `~/bin` and `~/.local/bin`) that contains both a
/// `repobin` entry and a `repobin.yaml` peer.
pub fn load_defaults_for_exe_or_env(
    repobin_exe: &Path,
    path_var: Option<&OsStr>,
    home_dir: Option<&Path>,
) -> Result<Option<LoadedDefaults>, DefaultsError> {
    let candidate = defaults_path(repobin_exe);
    if let Some(loaded) = load_defaults_at(&candidate)? {
        return Ok(Some(loaded));
    }

    let exe_parent = repobin_exe.parent();
    for dir in candidate_default_dirs(path_var, home_dir) {
        if dir.as_os_str().is_empty() || Some(dir.as_path()) == exe_parent {
            continue;
        }
        if std::fs::symlink_metadata(dir.join("repobin")).is_err() {
            continue;
        }
        let path_candidate = dir.join(DEFAULTS_FILE_NAME);
        if let Some(mut loaded) = load_defaults_at(&path_candidate)? {
            loaded.peer_dir = Some(dir);
            return Ok(Some(loaded));
        }
    }
    Ok(None)
}

pub fn write_defaults(path: &Path, config: &DefaultsConfig) -> Result<(), DefaultsError> {
    config.validate()?;
    let serialized = serde_yaml::to_string(config).map_err(|source| DefaultsError::Serialize {
        path: path.to_path_buf(),
        source,
    })?;
    std::fs::write(path, serialized).map_err(|source| DefaultsError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn stops_at_first_dir_with_repobin_and_yaml() {
        let temp = TempDir::new().unwrap();
        let bundle = temp.path().join("bundle");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::create_dir_all(&bundle).unwrap();
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();

        let exe = bundle.join("repobin");
        fs::write(&exe, b"").unwrap();
        fs::write(first.join("repobin"), b"").unwrap();
        fs::write(
            first.join(DEFAULTS_FILE_NAME),
            "version: 1\ntools:\n  other:\n    repo: https://first.invalid/repo.git\n",
        )
        .unwrap();
        fs::write(second.join("repobin"), b"").unwrap();
        fs::write(
            second.join(DEFAULTS_FILE_NAME),
            "version: 1\ntools:\n  checkleft:\n    repo: https://second.invalid/repo.git\n",
        )
        .unwrap();

        let path_var = std::env::join_paths([&bundle, &first, &second]).unwrap();
        let loaded = load_defaults_for_exe_or_env(&exe, Some(&path_var), None)
            .unwrap()
            .expect("must return first matching dir");
        assert_eq!(loaded.path, first.join(DEFAULTS_FILE_NAME));
        assert_eq!(loaded.peer_dir.as_deref(), Some(first.as_path()));
        assert!(!loaded.config.tools.contains_key("checkleft"));
        assert!(loaded.config.tools.contains_key("other"));
    }
}
