//! Resolve the path to Boss's `state.db`.

use std::ffi::OsString;
use std::path::PathBuf;

const STATE_DB_FILE: &str = "state.db";
const DEFAULT_STATE_DIR: &str = "Library/Application Support/Boss";

/// `HOME` is unset and neither `--state-root` nor `BOSS_DB_PATH` was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolveDbPathError;

impl std::fmt::Display for ResolveDbPathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cannot resolve Boss state.db: HOME is unset; pass --state-root")
    }
}

impl std::error::Error for ResolveDbPathError {}

/// Resolve the path to `state.db`. An explicit `state_root` wins, then
/// `BOSS_DB_PATH` (the same override the engine uses), then
/// `$HOME/Library/Application Support/Boss/state.db`.
pub fn resolve_db_path(state_root: Option<PathBuf>) -> Result<PathBuf, ResolveDbPathError> {
    resolve_db_path_from(state_root, std::env::var_os("BOSS_DB_PATH"), std::env::var_os("HOME"))
}

fn resolve_db_path_from(
    state_root: Option<PathBuf>,
    boss_db_path: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf, ResolveDbPathError> {
    if let Some(root) = state_root {
        return Ok(root.join(STATE_DB_FILE));
    }
    if let Some(path) = boss_db_path {
        return Ok(PathBuf::from(path));
    }
    let home = home.ok_or(ResolveDbPathError)?;
    Ok(PathBuf::from(home).join(DEFAULT_STATE_DIR).join(STATE_DB_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_root_wins_over_env() {
        let root = PathBuf::from("/tmp/boss-state");
        let path = resolve_db_path_from(
            Some(root.clone()),
            Some(OsString::from("/from/env/state.db")),
            Some(OsString::from("/home/user")),
        )
        .unwrap();
        assert_eq!(path, root.join("state.db"));
    }

    #[test]
    fn boss_db_path_wins_over_home() {
        let path = resolve_db_path_from(
            None,
            Some(OsString::from("/from/env/state.db")),
            Some(OsString::from("/home/user")),
        )
        .unwrap();
        assert_eq!(path, PathBuf::from("/from/env/state.db"));
    }

    #[test]
    fn home_fallback() {
        let path = resolve_db_path_from(None, None, Some(OsString::from("/home/user"))).unwrap();
        assert_eq!(
            path,
            PathBuf::from("/home/user/Library/Application Support/Boss/state.db")
        );
    }

    #[test]
    fn missing_home_is_an_error() {
        let err = resolve_db_path_from(None, None, None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "cannot resolve Boss state.db: HOME is unset; pass --state-root"
        );
    }
}
