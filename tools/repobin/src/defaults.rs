use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app::RepobinError;

pub const DEFAULTS_FILE_NAME: &str = "repobin.yaml";
const SUPPORTED_VERSION: u32 = 1;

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
}

impl DefaultsConfig {
    pub fn empty() -> Self {
        Self {
            version: SUPPORTED_VERSION,
            tools: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<(), RepobinError> {
        if self.version != SUPPORTED_VERSION {
            return Err(RepobinError::UnsupportedDefaultsVersion { version: self.version });
        }
        for (name, tool) in &self.tools {
            if tool.repo.trim().is_empty() {
                return Err(RepobinError::InvalidDefaults(format!(
                    "tool `{name}` must declare a non-empty repo URL"
                )));
            }
            if let Some(sha) = &tool.sha {
                let sha = sha.trim();
                if sha.is_empty() || sha.len() > 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(RepobinError::InvalidDefaults(format!(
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

pub fn load_defaults_at(path: &Path) -> Result<Option<LoadedDefaults>, RepobinError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RepobinError::ReadDefaults {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let config: DefaultsConfig = serde_yaml::from_str(&raw).map_err(|source| RepobinError::ParseDefaults {
        path: path.to_path_buf(),
        source,
    })?;
    config.validate()?;
    Ok(Some(LoadedDefaults {
        path: path.to_path_buf(),
        config,
    }))
}

/// Resolve default-mode configuration from `<repobin_exe_dir>/repobin.yaml`,
/// falling back to any installed repobin bin directory on `PATH` (or standard
/// user install locations `~/bin` and `~/.local/bin` when `PATH` comes from
/// macOS GUI `launchd`) that contains both a `repobin` entry and a
/// `repobin.yaml` peer.
pub fn load_defaults_for_exe_or_env(
    repobin_exe: &Path,
    path_var: Option<&std::ffi::OsStr>,
    home_dir: Option<&Path>,
) -> Result<Option<LoadedDefaults>, RepobinError> {
    let candidate = defaults_path(repobin_exe);
    if let Some(loaded) = load_defaults_at(&candidate)? {
        return Ok(Some(loaded));
    }

    let exe_parent = repobin_exe.parent();
    let mut candidate_dirs: Vec<PathBuf> = path_var
        .map(|raw| std::env::split_paths(raw).collect())
        .unwrap_or_default();
    if let Some(home) = home_dir {
        candidate_dirs.push(home.join("bin"));
        candidate_dirs.push(home.join(".local/bin"));
    }

    for dir in candidate_dirs {
        if dir.as_os_str().is_empty() || Some(dir.as_path()) == exe_parent {
            continue;
        }
        if std::fs::symlink_metadata(dir.join("repobin")).is_err() {
            continue;
        }
        let path_candidate = dir.join(DEFAULTS_FILE_NAME);
        if let Some(loaded) = load_defaults_at(&path_candidate)? {
            if let Some(warning) = stale_peer_repobin_warning(repobin_exe, &dir) {
                eprintln!("{warning}");
            }
            return Ok(Some(loaded));
        }
    }
    Ok(None)
}

/// When default-mode yaml is loaded from a peer install directory whose
/// `repobin` binary is a different or older build than the running
/// executable, return a stderr warning that names the stale path and the
/// copy that repairs it. Same-file installs (canonical path match) and
/// peer binaries that are newer with the same size are left quiet.
pub(crate) fn stale_peer_repobin_warning(running_exe: &Path, peer_dir: &Path) -> Option<String> {
    let peer = peer_dir.join("repobin");
    let running_canon = std::fs::canonicalize(running_exe).ok()?;
    let peer_canon = std::fs::canonicalize(&peer).ok()?;
    if running_canon == peer_canon {
        return None;
    }
    let running_meta = std::fs::metadata(&running_canon).ok()?;
    let peer_meta = std::fs::metadata(&peer_canon).ok()?;
    let peer_is_older = match (peer_meta.modified().ok(), running_meta.modified().ok()) {
        (Some(peer_mtime), Some(running_mtime)) => peer_mtime < running_mtime,
        _ => false,
    };
    if peer_meta.len() == running_meta.len() && !peer_is_older {
        return None;
    }
    Some(format!(
        "repobin: `{}` is a different or older build than this binary (`{}`). \
         Default-mode config is loaded from `{}`, but shells that resolve `checkleft` \
         from PATH still execute the stale peer. Replace it with: cp \"{}\" \"{}\"",
        peer.display(),
        running_exe.display(),
        peer_dir.join(DEFAULTS_FILE_NAME).display(),
        running_exe.display(),
        peer.display(),
    ))
}

pub fn write_defaults(path: &Path, config: &DefaultsConfig) -> Result<(), RepobinError> {
    config.validate()?;
    let serialized = serde_yaml::to_string(config).map_err(|source| RepobinError::SerializeDefaults {
        path: path.to_path_buf(),
        source,
    })?;
    std::fs::write(path, serialized).map_err(|source| RepobinError::WriteDefaults {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use tempfile::TempDir;

    use super::{DEFAULTS_FILE_NAME, DefaultsConfig, DefaultsTool, defaults_path, load_defaults_at, write_defaults};

    #[test]
    fn defaults_path_sits_next_to_binary() {
        let path = defaults_path(std::path::Path::new("/Users/test/bin/repobin"));
        assert_eq!(path, std::path::Path::new("/Users/test/bin").join(DEFAULTS_FILE_NAME));
    }

    #[test]
    fn load_returns_none_when_file_missing() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("repobin.yaml");
        let loaded = load_defaults_at(&path).unwrap();
        assert!(loaded.is_none());
    }

    #[test]
    fn round_trips_through_yaml() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("repobin.yaml");
        let mut tools = BTreeMap::new();
        tools.insert(
            "boss".to_string(),
            DefaultsTool {
                repo: "https://example.com/mono.git".to_string(),
                sha: None,
            },
        );
        let config = DefaultsConfig { version: 1, tools };
        write_defaults(&path, &config).unwrap();

        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("boss"));
        assert!(raw.contains("https://example.com/mono.git"));

        let loaded = load_defaults_at(&path).unwrap().unwrap();
        assert_eq!(loaded.config, config);
    }

    #[test]
    fn round_trips_sha_field() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("repobin.yaml");
        let mut tools = BTreeMap::new();
        tools.insert(
            "boss".to_string(),
            DefaultsTool {
                repo: "https://example.com/mono.git".to_string(),
                sha: Some("4baa8fa5e7b2c1d09a3f6b8c2e1d4f7a9b5c3e8d".to_string()),
            },
        );
        tools.insert(
            "cube".to_string(),
            DefaultsTool {
                repo: "https://example.com/mono.git".to_string(),
                sha: None,
            },
        );
        let config = DefaultsConfig { version: 1, tools };
        write_defaults(&path, &config).unwrap();

        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("4baa8fa5e7b2c1d09a3f6b8c2e1d4f7a9b5c3e8d"));
        assert!(!raw.contains("sha: ~"), "None sha must be omitted");

        let loaded = load_defaults_at(&path).unwrap().unwrap();
        assert_eq!(loaded.config, config);
    }

    #[test]
    fn accepts_short_sha() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("repobin.yaml");
        fs::write(
            &path,
            "version: 1\ntools:\n  boss:\n    repo: https://x.git\n    sha: \"4baa8fa\"\n",
        )
        .unwrap();
        let loaded = load_defaults_at(&path).unwrap().unwrap();
        assert_eq!(loaded.config.tools["boss"].sha.as_deref(), Some("4baa8fa"));
    }

    #[test]
    fn rejects_invalid_sha() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("repobin.yaml");
        fs::write(
            &path,
            "version: 1\ntools:\n  boss:\n    repo: https://x.git\n    sha: \"not-hex!\"\n",
        )
        .unwrap();
        let err = load_defaults_at(&path).unwrap_err();
        assert!(err.to_string().contains("invalid sha"), "got error: {err}");
    }

    #[test]
    fn rejects_empty_repo() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("repobin.yaml");
        fs::write(&path, "version: 1\ntools:\n  boss:\n    repo: \"\"\n").unwrap();
        let err = load_defaults_at(&path).unwrap_err();
        assert!(err.to_string().contains("non-empty repo URL"), "got error: {err}");
    }

    #[test]
    fn rejects_unsupported_version() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("repobin.yaml");
        fs::write(&path, "version: 99\ntools: {}\n").unwrap();
        let err = load_defaults_at(&path).unwrap_err();
        assert!(err.to_string().contains("unsupported"), "got error: {err}");
    }

    #[test]
    fn bundled_repobin_discovers_defaults_from_installed_dir_on_path() {
        let temp = TempDir::new().unwrap();
        let bundle_dir = temp.path().join("Boss.app/Contents/Resources/bin");
        let user_bin = temp.path().join("home/bin");
        let unrelated_dir = temp.path().join("unrelated");
        fs::create_dir_all(&bundle_dir).unwrap();
        fs::create_dir_all(&user_bin).unwrap();
        fs::create_dir_all(&unrelated_dir).unwrap();

        let bundled_exe = bundle_dir.join("repobin");
        fs::write(&bundled_exe, b"").unwrap();
        // Unrelated directory with a stray repobin.yaml but no repobin binary must be ignored.
        fs::write(
            unrelated_dir.join(DEFAULTS_FILE_NAME),
            "version: 1\ntools:\n  checkleft:\n    repo: https://wrong.invalid/repo.git\n",
        )
        .unwrap();
        // Installed user bin directory has both repobin and repobin.yaml.
        fs::write(user_bin.join("repobin"), b"").unwrap();
        fs::write(
            user_bin.join(DEFAULTS_FILE_NAME),
            "version: 1\ntools:\n  checkleft:\n    repo: git@github.com:spinyfin/mono.git\n",
        )
        .unwrap();

        let path_var = std::env::join_paths([&bundle_dir, &unrelated_dir, &user_bin]).unwrap();
        let loaded = super::load_defaults_for_exe_or_env(&bundled_exe, Some(&path_var), None)
            .unwrap()
            .expect("must discover repobin.yaml from installed bin dir on PATH");
        assert_eq!(loaded.path, user_bin.join(DEFAULTS_FILE_NAME));
        assert_eq!(
            loaded.config.tools["checkleft"].repo,
            "git@github.com:spinyfin/mono.git"
        );

        // Also discovers ~/bin/repobin.yaml when GUI launchd PATH omits ~/bin.
        let launchd_path = std::env::join_paths([&bundle_dir]).unwrap();
        let via_home =
            super::load_defaults_for_exe_or_env(&bundled_exe, Some(&launchd_path), Some(&temp.path().join("home")))
                .unwrap()
                .expect("must discover ~/bin/repobin.yaml via home_dir when PATH is minimal");
        assert_eq!(via_home.path, user_bin.join(DEFAULTS_FILE_NAME));
    }

    #[test]
    fn warns_when_peer_repobin_is_a_different_or_older_build() {
        let temp = TempDir::new().unwrap();
        let bundle = temp.path().join("bundle");
        let peer = temp.path().join("home/bin");
        fs::create_dir_all(&bundle).unwrap();
        fs::create_dir_all(&peer).unwrap();
        let running = bundle.join("repobin");
        let stale = peer.join("repobin");
        fs::write(&running, b"bundled-repobin-newer-build").unwrap();
        fs::write(&stale, b"old").unwrap();

        let warning = super::stale_peer_repobin_warning(&running, &peer).expect("must warn");
        assert!(
            warning.contains(&stale.display().to_string()),
            "warning must name the stale path: {warning}"
        );
        assert!(
            warning.contains(&format!("cp \"{}\" \"{}\"", running.display(), stale.display())),
            "warning must name the repair copy: {warning}"
        );
        assert!(
            super::stale_peer_repobin_warning(&running, bundle.as_path()).is_none(),
            "same-directory install must stay quiet"
        );
    }
}
