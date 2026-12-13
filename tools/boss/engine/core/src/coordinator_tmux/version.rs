//! Compatibility paths for coordinator version and directory helpers.

pub use super::claude_version::coordinator_update_available;

/// Resolve the production coordinator session directory under Application Support.
pub fn coordinator_working_directory() -> anyhow::Result<std::path::PathBuf> {
    let home =
        std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME is required for the coordinator session"))?;
    Ok(std::path::PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join("Boss")
        .join("boss-session"))
}
