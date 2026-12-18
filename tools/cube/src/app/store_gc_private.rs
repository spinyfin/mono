//! Private operation objects, and durable import of completed rewrites.
use super::*;
use std::io::Write;

/// Keep copied-repository configuration as private as its operation store.
pub(super) fn invocation(source: &Path, args: &[&str]) -> CommandInvocation {
    let mut invocation = gated_jj_invocation(source, args);
    if source
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(SCRATCH_PREFIX))
    {
        for name in ["HOME", "XDG_CONFIG_HOME"] {
            invocation.env.push((name.into(), source.display().to_string()));
        }
    }
    invocation
}

/// Seed or catch up a private store with immutable input objects. Hard links
/// share bytes, but new directory entries made by jj stay private.
pub(super) fn link_missing(source: &Path, destination: &Path) -> Result<()> {
    transfer(source, destination, false)
}

fn transfer(source: &Path, destination: &Path, durable: bool) -> Result<()> {
    let kind = fs::symlink_metadata(source).map_err(CubeError::Io)?.file_type();
    if kind.is_dir() {
        fs::create_dir_all(destination).map_err(CubeError::Io)?;
        for entry in fs::read_dir(source).map_err(CubeError::Io)? {
            let entry = entry.map_err(CubeError::Io)?;
            transfer(&entry.path(), &destination.join(entry.file_name()), durable)?;
        }
        if durable {
            fs::File::open(destination)
                .and_then(|file| file.sync_all())
                .map_err(CubeError::Io)?;
        }
    } else if kind.is_file() {
        match fs::hard_link(source, destination) {
            Ok(()) => {
                if durable {
                    fs::File::open(destination)
                        .and_then(|file| file.sync_all())
                        .map_err(CubeError::Io)?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(CubeError::Io(error)),
        }
    } else {
        return Err(CubeError::InvalidArgument(format!(
            "unexpected operation store entry: {}",
            source.display()
        )));
    }
    Ok(())
}

/// Atomic replacement: a failed journal update leaves the previous record
/// intact. Complete this before any objects enter the live store.
pub(super) fn persist_heads(scratch: &Path, heads: &[String]) -> Result<()> {
    let mut record = tempfile::NamedTempFile::new_in(scratch).map_err(CubeError::Io)?;
    record.write_all(heads.join("\n").as_bytes()).map_err(CubeError::Io)?;
    record.as_file().sync_all().map_err(CubeError::Io)?;
    record
        .persist(scratch.join(PRODUCED_FILE))
        .map_err(|error| CubeError::Io(error.error))?;
    fs::File::open(scratch)
        .and_then(|file| file.sync_all())
        .map_err(CubeError::Io)
}

/// Only invoked after the heads record is durable. The complete private
/// graph remains available to cleanup if an import stops partway through.
pub(super) fn import(scratch: &Path, source: &Path) -> Result<()> {
    transfer(
        &scratch.join(".jj/repo/op_store"),
        &source.join(".jj/repo/op_store"),
        true,
    )
}
