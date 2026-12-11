//! Reading and writing one release by its id.
//!
//! A draft release is addressed by id everywhere a run changes it. GitHub
//! reports a draft whose tag it has detached as `untagged-<hash>`, and every
//! lookup by tag (`gh release view`, `gh release upload`, `gh release edit`)
//! then answers "release not found" for a draft that is still there. The id
//! does not change, so a run that has found the release once can keep working
//! on it however GitHub names its tag.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use tempfile::NamedTempFile;

use crate::release_state::{Pages, find_release_by_tag, list_releases};
use crate::{Command, CommandRunner, ReleaseConfig, retry_command};

pub(crate) const NETWORK_ATTEMPTS: usize = 3;
const UPLOAD_ATTEMPTS: usize = 3;
pub(crate) const API_TIMEOUT: Duration = Duration::from_secs(30);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const DEFAULT_BACKOFF: Duration = Duration::from_secs(5);
const UPLOAD_BACKOFF: Duration = Duration::from_secs(15);

/// One release as GitHub's REST API describes it, draft or published.
#[derive(Debug, Deserialize)]
pub(crate) struct ReleaseView {
    pub id: u64,
    /// What GitHub reports now. For a draft that lost its tag this is
    /// `untagged-<hash>`, not the tag the release is for.
    pub tag_name: String,
    #[serde(default)]
    pub target_commitish: Option<String>,
    #[serde(default)]
    pub assets: Vec<ReleaseViewAsset>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(rename = "draft")]
    pub is_draft: bool,
}

/// One uploaded asset. URLs and timestamps are metadata, not upload identity.
#[derive(Debug, Deserialize)]
pub(crate) struct ReleaseViewAsset {
    pub id: u64,
    pub name: String,
    /// The asset's address in the REST API, which serves its bytes to a request
    /// that accepts `application/octet-stream`. A draft's assets have no
    /// public address, so this is the one verification downloads from.
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub digest: Option<String>,
    pub state: String,
}

impl ReleaseViewAsset {
    /// Replacing an asset allocates a new id, even for identical bytes. Draft
    /// edits can change browser URLs, and upload timestamps can settle without
    /// replacing the bytes downloaded from the stable asset API address.
    pub(crate) fn same_upload(&self, other: &Self) -> bool {
        self.id == other.id
            && self.name == other.name
            && self.size == other.size
            && self.digest == other.digest
            && self.state == "uploaded"
            && other.state == "uploaded"
    }

    pub(crate) fn download_url(&self) -> &str {
        if !self.url.trim().is_empty() {
            &self.url
        } else {
            &self.browser_download_url
        }
    }
}

/// Reads the release for `tag`. Unlike GitHub's lookup by tag, this finds
/// drafts, including a draft GitHub reports as untagged.
pub(crate) fn view_release(runner: &impl CommandRunner, config: &ReleaseConfig, tag: &str) -> Result<ReleaseView> {
    let id = find_release_id(runner, config, tag)?;
    view_release_by_id(runner, config, tag, id)
}

/// Reads one release by id. `tag` only names the release in errors.
pub(crate) fn view_release_by_id(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    tag: &str,
    id: u64,
) -> Result<ReleaseView> {
    read_release_by_id(runner, &config.repo, tag, id)
}

pub(crate) fn read_release_by_id<T: serde::de::DeserializeOwned>(
    runner: &impl CommandRunner,
    repo: &str,
    tag: &str,
    id: u64,
) -> Result<T> {
    let command = Command::new("gh", ["api".to_owned(), format!("repos/{repo}/releases/{id}")]);
    let output = retry_command(
        runner,
        "gh api",
        &command,
        API_TIMEOUT,
        NETWORK_ATTEMPTS,
        DEFAULT_BACKOFF,
    )
    .map_err(|error| anyhow!("{error}"))?;
    serde_json::from_str(&output.stdout)
        .with_context(|| format!("could not read GitHub's description of release {tag}"))
}

/// Edits a draft with its tag and target preserved, then verifies its tag by id.
pub(crate) fn edit_draft(
    runner: &impl CommandRunner,
    repo: &str,
    id: u64,
    tag: &str,
    mut fields: serde_json::Value,
) -> Result<ReleaseView> {
    if id == 0 {
        bail!("GitHub did not report an id for release {tag}; cannot edit it");
    }
    let current: ReleaseView = read_release_by_id(runner, repo, tag, id)?;
    if !current.is_draft {
        bail!("release {tag} is no longer a draft; not editing it");
    }
    let target = current
        .target_commitish
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .with_context(|| format!("release {tag} has no target_commitish; cannot safely edit it"))?;
    fields["tag_name"] = tag.into();
    fields["target_commitish"] = target.into();
    let (command, _payload) = patch_command(repo, id, &fields)?;
    retry_command(
        runner,
        "release edit",
        &command,
        API_TIMEOUT,
        NETWORK_ATTEMPTS,
        DEFAULT_BACKOFF,
    )
    .map_err(|error| anyhow!("{error}"))?;
    let after: ReleaseView = read_release_by_id(runner, repo, tag, id)?;
    if after.tag_name != tag {
        return Err(crate::draft_recovery::DraftTagChanged {
            tag: tag.to_owned(),
            now: after.tag_name,
        }
        .into());
    }
    Ok(after)
}

/// Finds the id of the release for `tag`. A draft being worked on is among the
/// newest releases, so the newest page is tried first.
fn find_release_id(runner: &impl CommandRunner, config: &ReleaseConfig, tag: &str) -> Result<u64> {
    for pages in [Pages::Newest, Pages::All] {
        let releases = list_releases(runner, &config.repo, pages)?;
        if let Some(release) = find_release_by_tag(&releases, config, tag) {
            if release.id == 0 {
                bail!("GitHub did not report an id for release {tag}");
            }
            return Ok(release.id);
        }
    }
    bail!("release {tag} was not found on {}", config.repo)
}

/// The command that edits release `id` with `fields`, and the file it reads
/// them from. The file must outlive the command.
pub(crate) fn patch_command(repo: &str, id: u64, fields: &serde_json::Value) -> Result<(Command, NamedTempFile)> {
    let mut payload = NamedTempFile::new().context("could not create a file for the release edit")?;
    serde_json::to_writer(&mut payload, fields).context("could not write the release edit")?;
    payload.flush().context("could not write the release edit")?;
    let command = Command::new(
        "gh",
        [
            "api".to_owned(),
            "-X".to_owned(),
            "PATCH".to_owned(),
            format!("repos/{repo}/releases/{id}"),
            "--input".to_owned(),
            payload.path().display().to_string(),
        ],
    );
    Ok((command, payload))
}

/// Uploads `path` to release `id` as `name`, replacing an asset of that name.
///
/// The release is addressed by id, so the upload does not depend on GitHub
/// still reporting the draft under its tag. An asset of the same name is
/// deleted first, as `gh release upload --clobber` would, which also clears
/// what an interrupted earlier attempt left behind.
pub(crate) fn upload_asset(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    tag: &str,
    id: u64,
    name: &str,
    path: &Path,
) -> Result<()> {
    let mut last_error = String::new();
    for attempt in 1..=UPLOAD_ATTEMPTS {
        match try_upload_asset(runner, config, tag, id, name, path) {
            Ok(()) => return Ok(()),
            Err(error) => last_error = format!("{error:#}"),
        }
        if attempt < UPLOAD_ATTEMPTS {
            let delay = UPLOAD_BACKOFF.saturating_mul(attempt as u32);
            eprintln!(
                "asset upload attempt {attempt}/{UPLOAD_ATTEMPTS} failed: {last_error}; retrying in {} seconds",
                delay.as_secs()
            );
            runner.sleep(delay);
        }
    }
    bail!("asset upload failed after {UPLOAD_ATTEMPTS} attempts: {last_error}")
}

fn try_upload_asset(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    tag: &str,
    id: u64,
    name: &str,
    path: &Path,
) -> Result<()> {
    let release = view_release_by_id(runner, config, tag, id)?;
    for stale in release.assets.iter().filter(|asset| asset.name == name) {
        let delete = Command::new(
            "gh",
            [
                "api".to_owned(),
                "-X".to_owned(),
                "DELETE".to_owned(),
                format!("repos/{}/releases/assets/{}", config.repo, stale.id),
            ],
        );
        run_bounded(runner, &delete, API_TIMEOUT)
            .with_context(|| format!("could not remove the earlier upload of {name}"))?;
    }
    let upload = Command::new(
        "gh",
        [
            "api".to_owned(),
            "-X".to_owned(),
            "POST".to_owned(),
            format!(
                "https://uploads.github.com/repos/{}/releases/{id}/assets?name={}",
                config.repo,
                percent_encode(name)
            ),
            "-H".to_owned(),
            "Content-Type: application/octet-stream".to_owned(),
            "--input".to_owned(),
            path.display().to_string(),
        ],
    );
    run_bounded(runner, &upload, UPLOAD_TIMEOUT).with_context(|| format!("could not upload {name}"))
}

fn run_bounded(runner: &impl CommandRunner, command: &Command, timeout: Duration) -> Result<()> {
    let output = runner
        .run_with_timeout(command, timeout)
        .map_err(|error| anyhow!("{error}"))?;
    if output.success {
        return Ok(());
    }
    let detail = output.stderr.trim();
    if detail.is_empty() {
        bail!("gh exited unsuccessfully");
    }
    bail!("{detail}")
}

/// Encodes `value` for use as a URL query value.
fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_null_and_empty_targets_are_rejected_before_any_patch() {
        struct ReadOnly(serde_json::Value);
        impl CommandRunner for ReadOnly {
            fn run(&self, command: &Command) -> std::result::Result<crate::CommandOutput, crate::RunnerError> {
                assert_eq!(command.args, ["api", "repos/example/project/releases/5"]);
                Ok(crate::CommandOutput {
                    success: true,
                    stdout: self.0.to_string(),
                    stderr: String::new(),
                })
            }
        }
        for target in [None, Some(serde_json::Value::Null), Some("".into()), Some("  ".into())] {
            let mut release = serde_json::json!({ "id": 5, "tag_name": "demo-v1.0.5", "draft": true });
            if let Some(target) = target {
                release["target_commitish"] = target;
            }
            let error = edit_draft(
                &ReadOnly(release),
                "example/project",
                5,
                "demo-v1.0.5",
                serde_json::json!({"body": "notes"}),
            )
            .expect_err("no trustworthy target");
            assert!(error.to_string().contains("no target_commitish"), "{error:#}");
        }
    }

    #[test]
    fn asset_names_are_encoded_for_a_query_string() {
        assert_eq!(percent_encode("Boss-1.0.10.zip.sha256"), "Boss-1.0.10.zip.sha256");
        assert_eq!(percent_encode("a b&c=d"), "a%20b%26c%3Dd");
    }

    #[test]
    fn upload_identity_ignores_metadata_but_requires_the_same_completed_content() {
        let original = serde_json::json!({
            "id": 863292710,
            "name": "Boss-1.0.1343.zip",
            "size": 127049879,
            "digest": "sha256:abc",
            "state": "uploaded",
            "url": "https://api.github.com/repos/example/project/releases/assets/863292710",
            "browser_download_url": "https://github.com/example/project/releases/download/untagged-first/Boss-1.0.1343.zip",
            "created_at": "2026-12-11T02:11:51Z",
            "updated_at": "2026-12-11T02:11:51Z",
        });
        let asset: ReleaseViewAsset = serde_json::from_value(original.clone()).expect("asset");
        for (field, value, same) in [
            ("updated_at", serde_json::json!("2026-12-11T02:12:06Z"), true),
            (
                "browser_download_url",
                serde_json::json!(
                    "https://github.com/example/project/releases/download/untagged-next/Boss-1.0.1343.zip"
                ),
                true,
            ),
            ("id", serde_json::json!(863292711), false),
            ("name", serde_json::json!("other.zip"), false),
            ("size", serde_json::json!(127049880), false),
            ("digest", serde_json::json!("sha256:def"), false),
            ("state", serde_json::json!("starter"), false),
        ] {
            let mut changed = original.clone();
            changed[field] = value;
            let other = serde_json::from_value(changed).expect("asset");
            assert_eq!(asset.same_upload(&other), same, "{field}");
            assert_eq!(other.same_upload(&asset), same, "{field}");
        }
    }

    #[test]
    fn an_asset_downloads_from_its_api_address_when_it_has_one() {
        let asset: ReleaseViewAsset = serde_json::from_value(serde_json::json!({
            "id": 5,
            "name": "demo-linux",
            "state": "uploaded",
            "url": "https://api.github.com/repos/example/project/releases/assets/5",
            "browser_download_url": "https://github.com/example/project/releases/download/t/demo-linux",
        }))
        .expect("asset");
        assert!(asset.download_url().contains("/releases/assets/5"));
    }
}
