//! The named results of a finished job. Clients name manifest entries; stored
//! files are addressed by manifest position, never by a client-supplied path.
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use capture_protocol::plan::CapturePlan;
use capture_protocol::sha256_hex;
use capture_protocol::v1::Artifact;
use capture_runner::build::{confined, png_dimensions};
use capture_runner::ownership::durable_write;
use serde::{Deserialize, Serialize};

pub const LOG_ARTIFACT: &str = "capture.log";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredArtifact {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub complete: bool,
}

impl StoredArtifact {
    pub fn to_proto(&self) -> Artifact {
        Artifact {
            name: self.name.clone(),
            size: self.size,
            sha256: self.sha256.clone(),
            media_type: self.media_type.clone(),
            width: self.width,
            height: self.height,
            complete: self.complete,
        }
    }
}

pub struct Export {
    pub artifacts: Vec<StoredArtifact>,
    /// Why some declared image is not among them.
    pub missing: Option<String>,
}

fn image(output: &Path, name: &str, limit: u64) -> Result<(Vec<u8>, u32, u32)> {
    let path = confined(output, name)?;
    ensure!(fs::symlink_metadata(&path)?.is_file(), "not a regular file");
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "image exceeds the byte limit");
    let (width, height) = png_dimensions(&bytes).context("not a PNG")?;
    ensure!(width != 0 && height != 0, "PNG dimensions must be nonzero");
    Ok((bytes, width, height))
}

/// Copy every valid declared image, then the retained log, into the job's
/// artifact directory. Repeating it replaces the previous copy.
pub fn export(job_root: &Path, plan: &CapturePlan, log: &[u8], log_complete: bool, image_bytes: u64) -> Result<Export> {
    let directory = job_root.join("artifacts");
    fs::create_dir_all(&directory)?;
    let mut export = Export {
        artifacts: Vec::new(),
        missing: None,
    };
    let mut keep = |bytes: &[u8], mut artifact: StoredArtifact| -> Result<()> {
        durable_write(&directory.join(export.artifacts.len().to_string()), bytes)?;
        artifact.size = bytes.len() as u64;
        artifact.sha256 = sha256_hex(bytes);
        export.artifacts.push(artifact);
        Ok(())
    };
    let mut missing = None;
    for state in &plan.states {
        match image(&job_root.join("output"), &state.output_png, image_bytes) {
            Ok((bytes, width, height)) => keep(
                &bytes,
                StoredArtifact {
                    name: state.output_png.clone(),
                    size: 0,
                    sha256: String::new(),
                    media_type: "image/png".into(),
                    width,
                    height,
                    complete: true,
                },
            )?,
            Err(error) => {
                missing.get_or_insert(format!("{}: {error:#}", state.output_png));
            }
        }
    }
    keep(
        log,
        StoredArtifact {
            name: LOG_ARTIFACT.into(),
            size: 0,
            sha256: String::new(),
            media_type: "text/plain".into(),
            width: 0,
            height: 0,
            complete: log_complete,
        },
    )?;
    export.missing = missing;
    Ok(export)
}

/// The stored file behind the manifest entry `name`, positioned at `offset`.
pub fn open(
    job_root: &Path,
    artifacts: &[StoredArtifact],
    name: &str,
    offset: u64,
) -> Result<Option<(StoredArtifact, File)>> {
    let Some(index) = artifacts.iter().position(|a| a.name == name) else {
        return Ok(None);
    };
    let mut file = File::open(job_root.join("artifacts").join(index.to_string()))?;
    file.seek(SeekFrom::Start(offset))?;
    Ok(Some((artifacts[index].clone(), file)))
}

#[cfg(test)]
mod dimension_tests {
    #[test]
    fn empty_png_dimensions_are_not_exported() {
        let dir = tempfile::tempdir().unwrap();
        for (width, height) in [(0u32, 1u32), (1, 0), (0, 0)] {
            let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
            bytes.extend(width.to_be_bytes());
            bytes.extend(height.to_be_bytes());
            std::fs::write(dir.path().join("empty.png"), bytes).unwrap();
            assert!(super::image(dir.path(), "empty.png", 1024).is_err());
        }
    }
}
