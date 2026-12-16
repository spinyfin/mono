//! Checks of an uploaded release asset against the metadata GitHub holds for it.
//!
//! GitHub computes a `sha256:` digest, a size and an upload state for every
//! release asset, drafts included. Comparing those with the bytes that were
//! uploaded verifies the upload without downloading the asset again. Every
//! check fails closed: a digest that is absent, null or not a SHA-256 is an
//! error, never a pass.

use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};

use crate::release_api::ReleaseViewAsset;

/// The SHA-256 of `path`, as lowercase hex.
pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("could not open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .with_context(|| format!("could not read {} for hashing", path.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The SHA-256 of `bytes`, as lowercase hex.
pub(crate) fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The completed upload's SHA-256 hex digest as reported by GitHub.
fn reported_sha256(asset: &ReleaseViewAsset) -> Result<String> {
    if asset.state != "uploaded" {
        bail!(
            "{} is in state {:?} on GitHub, not \"uploaded\"",
            asset.name,
            asset.state
        );
    }
    let digest = asset
        .digest
        .as_deref()
        .ok_or_else(|| anyhow!("GitHub reported no digest for {}; it cannot be verified", asset.name))?;
    let hex = digest.strip_prefix("sha256:").ok_or_else(|| {
        anyhow!(
            "GitHub reported digest {digest:?} for {}, which is not a sha256 digest; it cannot be verified",
            asset.name
        )
    })?;
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!(
            "GitHub reported digest {digest:?} for {}, which is not a valid sha256 digest",
            asset.name
        );
    }
    Ok(hex.to_ascii_lowercase())
}

/// Requires GitHub's record of a just-uploaded asset to match the local file.
pub(crate) fn verify_uploaded(asset: &ReleaseViewAsset, local_size: u64, local_sha256: &str) -> Result<()> {
    let reported = reported_sha256(asset)?;
    if asset.size != local_size {
        bail!(
            "{} is {} bytes on GitHub but {local_size} bytes locally",
            asset.name,
            asset.size
        );
    }
    if reported != local_sha256.to_ascii_lowercase() {
        bail!(
            "{} has sha256 {reported} on GitHub but {local_sha256} locally",
            asset.name
        );
    }
    Ok(())
}

/// Requires a published-to-be asset to hold the content its checksum sidecar names.
pub(crate) fn verify_against_sidecar(asset: &ReleaseViewAsset, sidecar_sha256: &str) -> Result<()> {
    let reported = reported_sha256(asset)?;
    if reported != sidecar_sha256.to_ascii_lowercase() {
        bail!(
            "checksum mismatch for {}: sidecar says {sidecar_sha256}, GitHub reports sha256 {reported}",
            asset.name
        );
    }
    Ok(())
}

/// Reads the checksum out of a `sha256sum -c` sidecar for `asset`.
pub(crate) fn checksum_from_sidecar(contents: &str, asset: &str) -> Result<String> {
    let sidecar = format!("{asset}.sha256");
    let mut lines = contents.lines();
    let line = lines
        .next()
        .ok_or_else(|| anyhow!("checksum sidecar {sidecar} is empty"))?;
    if lines.any(|line| !line.is_empty()) {
        bail!("checksum sidecar {sidecar} must contain one checksum");
    }
    let (checksum, recorded_name) = line
        .split_once("  ")
        .ok_or_else(|| anyhow!("checksum sidecar {sidecar} is not in sha256sum -c format"))?;
    if recorded_name != asset {
        bail!("checksum sidecar {sidecar} names {recorded_name:?}, expected {asset:?}");
    }
    if checksum.len() != 64 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("checksum sidecar {sidecar} has an invalid SHA-256 digest");
    }
    Ok(checksum.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn asset(state: &str, size: u64, digest: Option<&str>) -> ReleaseViewAsset {
        serde_json::from_value(serde_json::json!({
            "id": 1, "name": "Boss-1.0.0.zip", "state": state, "size": size, "digest": digest,
        }))
        .expect("asset")
    }

    #[test]
    fn matching_upload_is_accepted() {
        verify_uploaded(&asset("uploaded", 10, Some(&format!("sha256:{HEX}"))), 10, HEX).expect("match");
    }

    #[test]
    fn digest_mismatch_fails() {
        let error = verify_uploaded(&asset("uploaded", 10, Some(&format!("sha256:{OTHER}"))), 10, HEX)
            .expect_err("digest differs");
        assert!(error.to_string().contains("sha256"), "{error:#}");
    }

    #[test]
    fn size_mismatch_fails() {
        let error =
            verify_uploaded(&asset("uploaded", 9, Some(&format!("sha256:{HEX}"))), 10, HEX).expect_err("size differs");
        assert!(error.to_string().contains("bytes"), "{error:#}");
    }

    #[test]
    fn an_upload_that_is_not_complete_fails() {
        for state in ["starter", "open", ""] {
            let error =
                verify_uploaded(&asset(state, 10, Some(&format!("sha256:{HEX}"))), 10, HEX).expect_err("not uploaded");
            assert!(error.to_string().contains("not \"uploaded\""), "{error:#}");
        }
    }

    #[test]
    fn a_missing_or_unusable_digest_fails_closed() {
        for digest in [
            None,
            Some(""),
            Some("sha512:abc"),
            Some(HEX),
            Some("sha256:"),
            Some("sha256:zz"),
        ] {
            let error = verify_uploaded(&asset("uploaded", 10, digest), 10, HEX).expect_err("no usable digest");
            assert!(error.to_string().contains("digest"), "{digest:?}: {error:#}");
            assert!(verify_against_sidecar(&asset("uploaded", 10, digest), HEX).is_err());
        }
    }

    #[test]
    fn sidecar_comparison_requires_the_same_digest() {
        let published = asset("uploaded", 10, Some(&format!("sha256:{HEX}")));
        verify_against_sidecar(&published, HEX).expect("match");
        let error = verify_against_sidecar(&published, OTHER).expect_err("mismatch");
        assert!(error.to_string().contains("checksum mismatch"), "{error:#}");
        assert!(verify_against_sidecar(&asset("starter", 10, Some(&format!("sha256:{HEX}"))), HEX).is_err());
    }

    #[test]
    fn sidecar_parsing_accepts_only_the_written_format() {
        assert_eq!(
            checksum_from_sidecar(&format!("{HEX}  a.zip\n"), "a.zip").expect("valid"),
            HEX
        );
        assert!(checksum_from_sidecar("", "a.zip").is_err());
        assert!(checksum_from_sidecar(&format!("{HEX}  b.zip\n"), "a.zip").is_err());
        assert!(checksum_from_sidecar(&format!("{HEX} a.zip\n"), "a.zip").is_err());
        assert!(checksum_from_sidecar("short  a.zip\n", "a.zip").is_err());
        assert!(checksum_from_sidecar(&format!("{HEX}  a.zip\nextra\n"), "a.zip").is_err());
    }
}
