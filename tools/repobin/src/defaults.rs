use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub use repobin_defaults::{DEFAULTS_FILE_NAME, DefaultsConfig, DefaultsTool, LoadedDefaults};

use crate::app::RepobinError;

static STALE_PEER_WARNING_EMITTED: AtomicBool = AtomicBool::new(false);

fn map_defaults_error(err: repobin_defaults::DefaultsError) -> RepobinError {
    match err {
        repobin_defaults::DefaultsError::UnsupportedVersion { version } => {
            RepobinError::UnsupportedDefaultsVersion { version }
        }
        repobin_defaults::DefaultsError::Invalid(message) => RepobinError::InvalidDefaults(message),
        repobin_defaults::DefaultsError::Read { path, source } => RepobinError::ReadDefaults { path, source },
        repobin_defaults::DefaultsError::Parse { path, source } => RepobinError::ParseDefaults { path, source },
        repobin_defaults::DefaultsError::Serialize { path, source } => RepobinError::SerializeDefaults { path, source },
        repobin_defaults::DefaultsError::Write { path, source } => RepobinError::WriteDefaults { path, source },
    }
}

pub fn load_defaults_at(path: &Path) -> Result<Option<LoadedDefaults>, RepobinError> {
    repobin_defaults::load_defaults_at(path).map_err(map_defaults_error)
}

/// Resolve default-mode configuration from `<repobin_exe_dir>/repobin.yaml`,
/// falling back to the first installed repobin bin directory on `PATH` (or
/// standard user install locations `~/bin` and `~/.local/bin` when `PATH`
/// comes from macOS GUI `launchd`) that contains both a `repobin` entry and a
/// `repobin.yaml` peer.
///
/// Emits a one-time stderr warning per process when default-mode config is
/// loaded from a peer directory whose `repobin` binary is stale.
pub fn load_defaults_for_exe_or_env(
    repobin_exe: &Path,
    path_var: Option<&std::ffi::OsStr>,
    home_dir: Option<&Path>,
    tool_name: &str,
) -> Result<Option<LoadedDefaults>, RepobinError> {
    let loaded =
        repobin_defaults::load_defaults_for_exe_or_env(repobin_exe, path_var, home_dir).map_err(map_defaults_error)?;
    if let Some(loaded) = &loaded
        && let Some(peer_dir) = &loaded.peer_dir
        && let Some(warning) =
            take_stale_peer_warning_once(&STALE_PEER_WARNING_EMITTED, repobin_exe, peer_dir, tool_name)
    {
        eprintln!("{warning}");
    }
    Ok(loaded)
}

fn take_stale_peer_warning_once(
    emitted: &AtomicBool,
    running_exe: &Path,
    peer_dir: &Path,
    tool_name: &str,
) -> Option<String> {
    let warning = stale_peer_repobin_warning(running_exe, peer_dir, tool_name)?;
    if emitted.swap(true, Ordering::Relaxed) {
        return None;
    }
    Some(warning)
}

/// When default-mode yaml is loaded from a peer install directory whose
/// `repobin` binary is a different or older build than the running
/// executable, return a stderr warning that names the stale path and an
/// atomic copy-then-rename command that safely replaces regular files and
/// symlinks alike. Same-file installs (canonical path match) and peer
/// binaries that are newer with the same size are left quiet.
pub(crate) fn stale_peer_repobin_warning(running_exe: &Path, peer_dir: &Path, tool_name: &str) -> Option<String> {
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
    let peer_tmp = format!("{}.tmp", peer.display());
    Some(format!(
        "repobin: `{}` is a different or older build than this binary (`{}`). \
         Default-mode config is loaded from `{}`, but shells that resolve `{tool_name}` \
         from PATH still execute the stale peer. Replace it with: \
         cp \"{}\" \"{peer_tmp}\" && mv -f \"{peer_tmp}\" \"{}\"",
        peer.display(),
        running_exe.display(),
        peer_dir.join(DEFAULTS_FILE_NAME).display(),
        running_exe.display(),
        peer.display(),
    ))
}

pub fn write_defaults(path: &Path, config: &DefaultsConfig) -> Result<(), RepobinError> {
    repobin_defaults::write_defaults(path, config).map_err(map_defaults_error)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    use repobin_defaults::defaults_path;
    use tempfile::TempDir;

    use super::{
        DEFAULTS_FILE_NAME, DefaultsConfig, DefaultsTool, load_defaults_at, take_stale_peer_warning_once,
        write_defaults,
    };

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
        let loaded = super::load_defaults_for_exe_or_env(&bundled_exe, Some(&path_var), None, "checkleft")
            .unwrap()
            .expect("must discover repobin.yaml from installed bin dir on PATH");
        assert_eq!(loaded.path, user_bin.join(DEFAULTS_FILE_NAME));
        assert_eq!(
            loaded.config.tools["checkleft"].repo,
            "git@github.com:spinyfin/mono.git"
        );

        // Also discovers ~/bin/repobin.yaml when GUI launchd PATH omits ~/bin.
        let launchd_path = std::env::join_paths([&bundle_dir]).unwrap();
        let via_home = super::load_defaults_for_exe_or_env(
            &bundled_exe,
            Some(&launchd_path),
            Some(&temp.path().join("home")),
            "checkleft",
        )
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

        let warning = super::stale_peer_repobin_warning(&running, &peer, "cube").expect("must warn");
        assert!(
            warning.contains(&stale.display().to_string()),
            "warning must name the stale path: {warning}"
        );
        assert!(
            warning.contains("shells that resolve `cube` from PATH"),
            "warning must interpolate the dispatched tool name: {warning}"
        );
        assert!(
            !warning.contains("checkleft"),
            "warning must not hardcode checkleft when dispatching another tool: {warning}"
        );
        assert!(
            warning.contains(&format!(
                "cp \"{}\" \"{}.tmp\" && mv -f \"{}.tmp\" \"{}\"",
                running.display(),
                stale.display(),
                stale.display(),
                stale.display(),
            )),
            "warning must suggest atomic copy-then-rename rather than overwriting through symlinks: {warning}"
        );
        assert!(
            super::stale_peer_repobin_warning(&running, bundle.as_path(), "cube").is_none(),
            "same-directory install must stay quiet"
        );

        let emitted = AtomicBool::new(false);
        assert!(
            take_stale_peer_warning_once(&emitted, &running, &peer, "cube").is_some(),
            "first call must emit the warning"
        );
        assert!(
            take_stale_peer_warning_once(&emitted, &running, &peer, "cube").is_none(),
            "subsequent calls in the same process (e.g. ExecTool NotFound retry) must not repeat the warning"
        );
    }
}
