//! Shared PEM encoding, certificate serials, and durable owner-only files.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rand::RngCore as _;
use rand::rngs::OsRng;
use rcgen::{BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyUsagePurpose, SerialNumber};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use time::OffsetDateTime;

#[derive(Debug, Error)]
pub enum MaterialError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path} is accessible by other users; material must be owner-only")]
    InsecurePermissions { path: PathBuf },
    #[error("{path} has an unexpected file type")]
    InvalidFileType { path: PathBuf },
}

/// The host CA retains its existing symlink policy; client API keys reject links.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileTypePolicy {
    FollowSymlinks,
    RejectSymlinks,
}

fn metadata(path: &Path, policy: FileTypePolicy) -> io::Result<fs::Metadata> {
    match policy {
        FileTypePolicy::FollowSymlinks => fs::metadata(path),
        FileTypePolicy::RejectSymlinks => fs::symlink_metadata(path),
    }
}

/// Encode DER bytes as a 64-column-wrapped PEM block.
pub fn pem_encode(label: &str, der: &[u8]) -> String {
    let body = STANDARD.encode(der);
    let mut pem = format!("-----BEGIN {label}-----\n");
    for line in body.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    pem
}

/// Generate a positive, nonzero 128-bit certificate serial.
pub fn random_serial() -> SerialNumber {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes[0] = (bytes[0] & 0x7f) | 0x40;
    SerialNumber::from_slice(&bytes)
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> MaterialError + '_ {
    move |source| MaterialError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Create a mode-0700 directory or validate its existing owner-only mode.
pub fn ensure_private_dir(dir: &Path, policy: FileTypePolicy) -> Result<(), MaterialError> {
    match metadata(dir, policy) {
        Ok(meta) if policy == FileTypePolicy::RejectSymlinks && !meta.is_dir() => {
            Err(MaterialError::InvalidFileType { path: dir.to_owned() })
        }
        Ok(meta) if meta.permissions().mode() & 0o077 == 0 => Ok(()),
        Ok(_) => Err(MaterialError::InsecurePermissions { path: dir.to_owned() }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(io_error(dir)),
        Err(err) => Err(io_error(dir)(err)),
    }
}

/// Read an optional owner-only key file under the caller's link policy.
pub fn read_private_file(path: &Path, policy: FileTypePolicy) -> Result<Option<String>, MaterialError> {
    match metadata(path, policy) {
        Ok(meta) if policy == FileTypePolicy::RejectSymlinks && !meta.is_file() => {
            return Err(MaterialError::InvalidFileType { path: path.to_owned() });
        }
        Ok(meta) if meta.permissions().mode() & 0o077 != 0 => {
            return Err(MaterialError::InsecurePermissions { path: path.to_owned() });
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_error(path)(err)),
    }
    fs::read_to_string(path).map(Some).map_err(io_error(path))
}

/// Atomically replace a file using a fresh mode-0600 inode and durable rename.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), MaterialError> {
    let temp = path.with_extension("tmp");
    let write = || -> io::Result<()> {
        // Unlink a stale temporary file (including a symlink), then create a
        // fresh inode so existing permissions can never survive the rename.
        match fs::remove_file(&temp) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        if let Some(parent) = path.parent() {
            fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    };
    write().map_err(io_error(path))
}

/// Convert certificate timestamps, retaining the epoch fallback for invalid times.
pub fn to_offset(time: SystemTime) -> OffsetDateTime {
    let seconds = time.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    OffsetDateTime::from_unix_timestamp(seconds).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// Common CA constraints and key usages, with caller-owned naming and validity.
pub fn ca_params(common_name: &str, not_before: SystemTime, not_after: SystemTime) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, common_name);
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = to_offset(not_before);
    params.not_after = to_offset(not_after);
    params.serial_number = Some(random_serial());
    params
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_material_refuses_symlinks_wrong_types_and_replaces_stale_temp_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tls");
        ensure_private_dir(&dir, FileTypePolicy::RejectSymlinks).unwrap();
        let key = dir.join("key.pem");
        let stale = key.with_extension("tmp");
        fs::write(&stale, "stale").unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o666)).unwrap();
        write_private_file(&key, b"private").unwrap();
        assert_eq!(fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            read_private_file(&key, FileTypePolicy::RejectSymlinks)
                .unwrap()
                .as_deref(),
            Some("private")
        );
        let link = tmp.path().join("linked-dir");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(matches!(
            ensure_private_dir(&link, FileTypePolicy::RejectSymlinks),
            Err(MaterialError::InvalidFileType { .. })
        ));
        assert!(matches!(
            ensure_private_dir(&key, FileTypePolicy::RejectSymlinks),
            Err(MaterialError::InvalidFileType { .. })
        ));
        assert!(matches!(
            read_private_file(&dir, FileTypePolicy::RejectSymlinks),
            Err(MaterialError::InvalidFileType { .. })
        ));
        let key_link = dir.join("linked-key");
        std::os::unix::fs::symlink(&key, &key_link).unwrap();
        assert!(matches!(
            read_private_file(&key_link, FileTypePolicy::RejectSymlinks),
            Err(MaterialError::InvalidFileType { .. })
        ));
        ensure_private_dir(&link, FileTypePolicy::FollowSymlinks).unwrap();
        assert_eq!(
            read_private_file(&key_link, FileTypePolicy::FollowSymlinks)
                .unwrap()
                .as_deref(),
            Some("private")
        );
        let another = dir.join("another.pem");
        // Use another destination whose temporary path is a symlink to the key.
        std::os::unix::fs::symlink(&key, another.with_extension("tmp")).unwrap();
        write_private_file(&another, b"replacement").unwrap();
        assert_eq!(
            read_private_file(&key, FileTypePolicy::RejectSymlinks)
                .unwrap()
                .as_deref(),
            Some("private")
        );
    }
}
