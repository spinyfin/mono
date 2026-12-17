//! Asynchronous GitHub mirror for Boss releases shipped on Cloudflare R2.
//!
//! `bin/release mirror` reads `boss/latest.json` from R2's public origin (no R2
//! or signing credentials required), finds every listed release whose GitHub
//! release is still a draft, and publishes them newest first by copying the
//! already-shipped bytes from R2 rather than rebuilding.

use std::fs;

use anyhow::{Context, Result, anyhow, bail, ensure};
use tempfile::tempdir;

use crate::asset_check::{sha256_bytes, sha256_file, verify_uploaded};
use crate::commands::nonempty;
use crate::draft_claim::strip_claim;
use crate::draft_recovery::{Severity, send_annotation};
use crate::r2::{self, PublicManifest, R2Config};
use crate::release_api::{ReleaseViewAsset, edit_draft, list_assets, upload_asset, view_release_by_id};
use crate::release_state::{
    Pages, find_release_by_tag, list_releases, resolve_last_release, resolve_last_released, restore_untagged_draft_tags,
};
use crate::version::matching_tag_counter;
use crate::{CommandRunner, ReleaseConfig};

const ANNOTATION_SUBJECT: &str = "github-mirror";

/// Summary of one `bin/release mirror` pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorReport {
    /// Release tags mirrored and published on GitHub during this run, newest first.
    pub mirrored: Vec<String>,
    /// Release tags in the R2 manifest that were already published on GitHub.
    pub already_published: Vec<String>,
}

/// Copies every R2-listed release whose GitHub release is still a draft from
/// the public R2 origin to GitHub, verifies GitHub's reported state, size and
/// SHA-256 digest against the manifest, and publishes each draft newest first.
///
/// Marks a mirrored release as GitHub's "latest" only when it is the newest
/// release overall across R2 and published GitHub releases. Any failure adds a
/// Buildkite warning annotation naming the versions still waiting on GitHub and
/// returns an error (the Buildkite step itself is `soft_fail: true`).
pub fn mirror(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    buildkite_job_id: Option<&str>,
) -> Result<MirrorReport> {
    let origin = R2Config::public_origin(config)?.context("release config has no [r2] table; nothing to mirror")?;

    let manifest = match r2::read_public_manifest(runner, config, true) {
        Ok(PublicManifest::Read(manifest)) => manifest,
        Ok(PublicManifest::NotConfigured) => bail!("release config has no [r2] table; nothing to mirror"),
        Ok(PublicManifest::Unavailable) => bail!("could not read the R2 release manifest; nothing to mirror"),
        Err(error) => {
            annotate_if_ci(
                runner,
                buildkite_job_id,
                &format!(
                    "GitHub mirror could not read `boss/latest.json` from `{origin}`.\n\n```\n{error:#}\n```\n\nShipped R2 releases remain live on R2; later builds will retry mirroring."
                ),
            );
            return Err(error);
        }
    };

    if manifest.releases.is_empty() {
        eprintln!("[release mirror] no shipped R2 releases in boss/latest.json");
        return Ok(MirrorReport::default());
    }

    let mut gh_releases = match list_releases(runner, &config.repo, Pages::All).and_then(|mut releases| {
        restore_untagged_draft_tags(&mut releases, config, None)?;
        Ok(releases)
    }) {
        Ok(releases) => releases,
        Err(error) => {
            let error = anyhow!(error).context("could not list GitHub releases for mirroring");
            annotate_if_ci(
                runner,
                buildkite_job_id,
                &format!(
                    "GitHub mirror could not list releases on `{}`.\n\n```\n{error:#}\n```\n\nShipped R2 releases remain live on R2; later builds will retry mirroring.",
                    config.repo
                ),
            );
            return Err(error);
        }
    };
    // Ensure releases remain deterministically ordered for lookup; sort manifest newest first.
    let mut entries = manifest.releases.clone();
    entries.sort_by(|a, b| {
        let va = r2::manifest::version(&a.version).unwrap_or([0, 0, 0]);
        let vb = r2::manifest::version(&b.version).unwrap_or([0, 0, 0]);
        vb.cmp(&va)
    });

    let mut report = MirrorReport::default();
    let mut pending = Vec::new();
    for entry in &entries {
        match find_release_by_tag(&gh_releases, config, &entry.tag) {
            Some(release) if !release.draft => {
                report.already_published.push(entry.tag.clone());
            }
            Some(release) => pending.push((entry, release.id)),
            None => {
                eprintln!(
                    "warning: R2 release {} ({}) has no GitHub release; skipping mirror",
                    entry.version, entry.tag
                );
            }
        }
    }
    // Release borrow of gh_releases before mutating GitHub state.
    gh_releases.clear();

    if pending.is_empty() {
        eprintln!("[release mirror] all shipped R2 releases are already published on GitHub");
        return Ok(report);
    }

    let mut failures: Vec<(String, String)> = Vec::new();
    for (entry, release_id) in pending {
        eprintln!(
            "[release mirror] mirroring {} ({}, id={})",
            entry.version, entry.tag, release_id
        );
        match mirror_one(runner, config, &origin, &manifest, entry, release_id) {
            Ok(()) => {
                eprintln!("[release mirror] published {} on GitHub", entry.tag);
                report.mirrored.push(entry.tag.clone());
            }
            Err(error) => {
                eprintln!("[release mirror] failed to mirror {}: {error:#}", entry.tag);
                failures.push((entry.tag.clone(), format!("{error:#}")));
            }
        }
    }

    if !failures.is_empty() {
        let tags: Vec<&str> = failures.iter().map(|(tag, _)| tag.as_str()).collect();
        let bullets: String = failures
            .iter()
            .map(|(tag, detail)| format!("- `{tag}`: {detail}\n"))
            .collect();
        let message = format!(
            "Boss releases shipped on R2 are not yet published on GitHub: {}.\n\n{bullets}\nThese releases remain live on R2; later scheduled builds will retry mirroring automatically.",
            tags.iter().map(|tag| format!("`{tag}`")).collect::<Vec<_>>().join(", "),
        );
        annotate_if_ci(runner, buildkite_job_id, &message);
        bail!(
            "failed to mirror {} release(s) to GitHub: {}",
            failures.len(),
            tags.join(", ")
        );
    }

    Ok(report)
}

fn mirror_one(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    origin: &str,
    manifest: &r2::Manifest,
    entry: &r2::Release,
    release_id: u64,
) -> Result<()> {
    if release_id == 0 {
        bail!("GitHub did not report an id for draft {}", entry.tag);
    }
    let view = view_release_by_id(runner, config, &entry.tag, release_id)?;
    if !view.is_draft {
        eprintln!("[release mirror] {} was already published on GitHub", entry.tag);
        return Ok(());
    }

    let zip_name = format!("Boss-{}.zip", entry.version);
    let sidecar_name = format!("{zip_name}.sha256");
    let sidecar_content = format!("{}  {zip_name}\n", entry.sha256);
    let sidecar_size = sidecar_content.len() as u64;
    let sidecar_sha256 = sha256_bytes(sidecar_content.as_bytes());

    let existing_assets = list_assets(runner, &config.repo, release_id)?;
    let zip_verified = single_verified_asset(&existing_assets, &zip_name, entry.size, &entry.sha256);
    let sidecar_verified = single_verified_asset(&existing_assets, &sidecar_name, sidecar_size, &sidecar_sha256);

    if !zip_verified || !sidecar_verified {
        let stage = tempdir().context("could not create staging directory for GitHub mirror")?;
        if !zip_verified {
            let zip_url = format!("{origin}/{}", entry.zip_key);
            let zip_path = stage.path().join(&zip_name);
            runner
                .download_public_file(&zip_url, &zip_path, entry.size)
                .map_err(|error| anyhow!("{error}"))
                .with_context(|| format!("could not download {} from R2", entry.zip_key))?;
            let actual_size = fs::metadata(&zip_path)
                .with_context(|| format!("could not stat downloaded {}", zip_path.display()))?
                .len();
            ensure!(
                actual_size == entry.size,
                "downloaded {} is {actual_size} bytes, expected {} from R2 manifest",
                zip_name,
                entry.size
            );
            let actual_sha256 = sha256_file(&zip_path)?;
            ensure!(
                actual_sha256 == entry.sha256,
                "downloaded {} has sha256 {actual_sha256}, expected {} from R2 manifest",
                zip_name,
                entry.sha256
            );
            upload_asset(runner, config, &entry.tag, release_id, &zip_name, &zip_path)
                .with_context(|| format!("could not upload {zip_name} to draft {}", entry.tag))?;
        } else {
            eprintln!(
                "[release mirror] {}: {zip_name} already matches R2 manifest on GitHub",
                entry.tag
            );
        }

        if !sidecar_verified {
            let sidecar_path = stage.path().join(&sidecar_name);
            fs::write(&sidecar_path, sidecar_content.as_bytes())
                .with_context(|| format!("could not write {sidecar_name}"))?;
            upload_asset(runner, config, &entry.tag, release_id, &sidecar_name, &sidecar_path)
                .with_context(|| format!("could not upload {sidecar_name} to draft {}", entry.tag))?;
        }
    }

    // Re-read the draft after uploading and verify GitHub's reported state,
    // size, and SHA-256 digest against the R2 manifest before publishing.
    let latest = view_release_by_id(runner, config, &entry.tag, release_id)?;
    if !latest.is_draft {
        return Ok(());
    }
    verify_single_asset(&latest.assets, &zip_name, entry.size, &entry.sha256, &entry.tag)?;
    verify_single_asset(&latest.assets, &sidecar_name, sidecar_size, &sidecar_sha256, &entry.tag)?;

    // Decided here, not before the transfer: a direct release can publish a
    // newer version while this one is still uploading.
    let is_newest = is_newest_release(runner, config, manifest, &entry.tag)
        .with_context(|| format!("could not decide whether {} is the latest release", entry.tag))?;
    eprintln!("[release mirror] publishing {} (latest={is_newest})", entry.tag);

    let mut fields = serde_json::json!({
        "draft": false,
        "make_latest": if is_newest { "true" } else { "false" },
    });
    if let Some(notes) = latest.body.as_deref().and_then(strip_claim) {
        fields["body"] = serde_json::Value::from(notes);
    }
    let published = edit_draft(runner, &config.repo, release_id, &entry.tag, fields)
        .with_context(|| format!("could not publish mirrored draft {}", entry.tag))?;
    ensure!(
        !published.is_draft,
        "requested publication of {}, but GitHub still reports it as a draft",
        entry.tag
    );
    Ok(())
}

/// Whether `tag` is at least as new as everything published on GitHub or listed
/// in the R2 manifest, read from GitHub now.
fn is_newest_release(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    manifest: &r2::Manifest,
    tag: &str,
) -> Result<bool> {
    let mut releases = list_releases(runner, &config.repo, Pages::All).map_err(|error| anyhow!(error))?;
    restore_untagged_draft_tags(&mut releases, config, None)?;
    let published = resolve_last_release(&releases, config, None)?.published;
    let newest = resolve_last_released(published.as_ref(), Some(manifest), config, None)?;
    let counter = matching_tag_counter(&config.version, &config.tag_prefix, None, tag)?;
    Ok(counter.is_some() && counter == newest.map(|released| released.counter))
}

fn single_verified_asset(assets: &[ReleaseViewAsset], name: &str, expected_size: u64, expected_sha256: &str) -> bool {
    let mut matching = assets.iter().filter(|asset| asset.name == name);
    let Some(asset) = matching.next() else {
        return false;
    };
    if matching.next().is_some() {
        return false;
    }
    verify_uploaded(asset, expected_size, expected_sha256).is_ok()
}

fn verify_single_asset(
    assets: &[ReleaseViewAsset],
    name: &str,
    expected_size: u64,
    expected_sha256: &str,
    tag: &str,
) -> Result<()> {
    let mut matching = assets.iter().filter(|asset| asset.name == name);
    let asset = matching
        .next()
        .ok_or_else(|| anyhow!("{name} is missing from draft {tag}; leaving it unpublished"))?;
    if matching.next().is_some() {
        bail!("{name} appears more than once on draft {tag}; leaving it unpublished");
    }
    verify_uploaded(asset, expected_size, expected_sha256)
        .with_context(|| format!("{name} on draft {tag} did not match R2 manifest; leaving it unpublished"))
}

fn annotate_if_ci(runner: &impl CommandRunner, buildkite_job_id: Option<&str>, message: &str) {
    if nonempty(buildkite_job_id).is_some() {
        send_annotation(runner, Severity::Warning, ANNOTATION_SUBJECT, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draft_claim::DraftClaim;
    use crate::fake_github::{FakeGitHub, NOW};
    use crate::r2::{Manifest, Release, manifest};

    const ORIGIN: &str = "https://downloads.dubh.dev";

    fn boss_config() -> ReleaseConfig {
        ReleaseConfig::parse(
            r#"
repo = "spinyfin/mono"
tag_prefix = "boss-v"
title_prefix = "Boss"
change_paths = ["tools/boss/"]
required_assets = ["Boss-{version}.zip"]
optional_assets = []

[version]
scheme = "patch-counter"
major_minor = "1.0"

[notes]
source = "github-generated"

[r2]
endpoint = ""
bucket = "boss-downloads"
region = "auto"
public_url = "https://downloads.dubh.dev"
keep = 20
"#,
        )
        .expect("parse boss config")
    }

    fn manifest_entry(patch: u64, bytes: &[u8]) -> Release {
        let version = format!("1.0.{patch}");
        let sha256 = sha256_bytes(bytes);
        let (zip_key, sha256_key) = manifest::keys(&version, &sha256);
        Release {
            version: version.clone(),
            tag: format!("boss-v{version}"),
            commit: format!("{patch:040x}"),
            published_at: "2026-12-15T21:00:00Z".into(),
            zip_key,
            sha256_key,
            size: bytes.len() as u64,
            sha256,
            notes_url: format!("https://github.com/spinyfin/mono/releases/tag/boss-v{version}"),
            notes: format!("Release notes for {version}\n"),
        }
    }

    fn publish_manifest(github: &FakeGitHub, entries: Vec<Release>) {
        let manifest = Manifest {
            releases: entries,
            ..Manifest::empty()
        };
        github.set_public_object(
            &format!("{ORIGIN}/boss/latest.json"),
            serde_json::to_vec(&manifest).expect("serialize manifest"),
        );
    }

    fn claim_for(tag: &str) -> DraftClaim {
        DraftClaim {
            claimed_at: NOW,
            scheduled_resumes: 0,
            tag: Some(tag.to_owned()),
            build_url: Some("https://ci.example/builds/99".to_owned()),
        }
    }

    #[test]
    fn mirrors_multiple_drafts_newest_first_and_marks_only_newest_as_latest() {
        let config = boss_config();
        let github = FakeGitHub::new("spinyfin/mono");
        let zip10 = b"boss 1.0.10 zip payload";
        let zip11 = b"boss 1.0.11 zip payload";
        let zip12 = b"boss 1.0.12 zip payload";
        let e10 = manifest_entry(10, zip10);
        let e11 = manifest_entry(11, zip11);
        let e12 = manifest_entry(12, zip12);

        github.set_public_object(&format!("{ORIGIN}/{}", e10.zip_key), zip10);
        github.set_public_object(&format!("{ORIGIN}/{}", e11.zip_key), zip11);
        github.set_public_object(&format!("{ORIGIN}/{}", e12.zip_key), zip12);
        publish_manifest(&github, vec![e12.clone(), e11.clone(), e10.clone()]);

        // 10 is a draft waiting for mirror; 11 is already published;
        // 12 is a detached draft waiting for mirror; 13 is an UNSHIPPED draft (not in manifest).
        github.add_release(FakeGitHub::release(
            10,
            "boss-v1.0.10",
            "Boss 1.0.10",
            true,
            &claim_for("boss-v1.0.10").write_into("Notes 10\n"),
        ));
        github.add_release(FakeGitHub::release(
            11,
            "boss-v1.0.11",
            "Boss 1.0.11",
            false,
            "Notes 11\n",
        ));
        github.add_release(FakeGitHub::release(
            12,
            "untagged-abc123",
            "Boss 1.0.12",
            true,
            &claim_for("boss-v1.0.12").write_into("Notes 12\n"),
        ));
        github.add_release(FakeGitHub::release(
            13,
            "boss-v1.0.13",
            "Boss 1.0.13",
            true,
            &claim_for("boss-v1.0.13").write_into("Unshipped 13\n"),
        ));

        let report = mirror(&github, &config, Some("job-1")).expect("mirror succeeds");
        assert_eq!(report.mirrored, vec!["boss-v1.0.12", "boss-v1.0.10"]);
        assert_eq!(report.already_published, vec!["boss-v1.0.11"]);

        // 12 was published newest-first with make_latest="true", tag restored, and claim stripped.
        let r12 = github.release_by_id(12).expect("r12");
        assert!(!r12.draft);
        assert_eq!(r12.tag_name, "boss-v1.0.12");
        assert_eq!(r12.body, "Notes 12\n");
        let edits12 = github.edits_of(12);
        assert_eq!(edits12.last().unwrap()["make_latest"], "true");

        // 10 was published second with make_latest="false" and claim stripped.
        let r10 = github.release_by_id(10).expect("r10");
        assert!(!r10.draft);
        assert_eq!(r10.body, "Notes 10\n");
        let edits10 = github.edits_of(10);
        assert_eq!(edits10.last().unwrap()["make_latest"], "false");

        // 13 is not in the manifest: mirror must never touch unshipped drafts.
        let r13 = github.release_by_id(13).expect("r13");
        assert!(r13.draft);
        assert!(github.edits_of(13).is_empty());
        assert!(r13.assets.is_empty());

        // No warning annotations on success.
        assert!(github.annotations().is_empty());
    }

    #[test]
    fn older_waiting_draft_is_not_marked_latest_when_github_has_newer_published_release() {
        let config = boss_config();
        let github = FakeGitHub::new("spinyfin/mono");
        let zip10 = b"boss 1.0.10 zip";
        let e10 = manifest_entry(10, zip10);
        github.set_public_object(&format!("{ORIGIN}/{}", e10.zip_key), zip10);
        publish_manifest(&github, vec![e10]);

        github.add_release(FakeGitHub::release(
            10,
            "boss-v1.0.10",
            "Boss 1.0.10",
            true,
            "Notes 10\n",
        ));
        // e.g. 1.0.11 was published directly on GitHub while BOSS_RELEASE_R2=0.
        github.add_release(FakeGitHub::release(
            11,
            "boss-v1.0.11",
            "Boss 1.0.11",
            false,
            "Notes 11\n",
        ));

        mirror(&github, &config, Some("job-1")).expect("mirror succeeds");
        assert!(github.is_published(10));
        assert_eq!(github.edits_of(10).last().unwrap()["make_latest"], "false");
    }

    #[test]
    fn draft_is_not_marked_latest_when_a_newer_release_is_published_during_the_transfer() {
        let config = boss_config();
        let github = FakeGitHub::new("spinyfin/mono").during_first_upload(|github| {
            github.add_release(FakeGitHub::release(
                11,
                "boss-v1.0.11",
                "Boss 1.0.11",
                false,
                "Notes 11\n",
            ));
        });
        let zip10 = b"boss 1.0.10 zip";
        let e10 = manifest_entry(10, zip10);
        github.set_public_object(&format!("{ORIGIN}/{}", e10.zip_key), zip10);
        publish_manifest(&github, vec![e10]);
        github.add_release(FakeGitHub::release(
            10,
            "boss-v1.0.10",
            "Boss 1.0.10",
            true,
            "Notes 10\n",
        ));

        mirror(&github, &config, Some("job-1")).expect("mirror succeeds");
        assert!(github.is_published(10));
        assert_eq!(github.edits_of(10).last().unwrap()["make_latest"], "false");
    }

    #[test]
    fn replaces_incomplete_starter_assets_before_publishing() {
        let config = boss_config();
        let github = FakeGitHub::new("spinyfin/mono");
        let zip10 = b"complete boss 1.0.10 zip";
        let e10 = manifest_entry(10, zip10);
        github.set_public_object(&format!("{ORIGIN}/{}", e10.zip_key), zip10);
        publish_manifest(&github, vec![e10]);

        github.add_release(FakeGitHub::release(
            10,
            "boss-v1.0.10",
            "Boss 1.0.10",
            true,
            "Notes 10\n",
        ));
        github.add_incomplete_asset(10, "Boss-1.0.10.zip", b"truncated");

        mirror(&github, &config, Some("job-1")).expect("mirror replaces starter asset and publishes");
        assert!(github.is_published(10));
        assert!(
            github.ran("gh api -X DELETE repos/spinyfin/mono/releases/assets/"),
            "starter asset must be deleted before re-upload"
        );
        let uploaded = github.release_by_id(10).expect("r10");
        let zip_asset = uploaded
            .assets
            .iter()
            .find(|a| a.name == "Boss-1.0.10.zip")
            .expect("zip asset");
        assert_eq!(zip_asset.state, "uploaded");
        assert_eq!(zip_asset.bytes, zip10);
    }

    #[test]
    fn skips_redownloading_zip_already_verified_on_github_draft() {
        let config = boss_config();
        let github = FakeGitHub::new("spinyfin/mono");
        let zip10 = b"already uploaded zip bytes";
        let e10 = manifest_entry(10, zip10);
        // Deliberately fail R2 download: mirror should notice the zip is already
        // uploaded with matching state/size/digest on GitHub and only upload the sidecar.
        github.fail_public_url(&format!("{ORIGIN}/{}", e10.zip_key), "should not download");
        publish_manifest(&github, vec![e10]);

        github.add_release(FakeGitHub::release(
            10,
            "boss-v1.0.10",
            "Boss 1.0.10",
            true,
            "Notes 10\n",
        ));
        github.add_asset(10, "Boss-1.0.10.zip", zip10);

        mirror(&github, &config, Some("job-1")).expect("publishes without re-downloading verified zip");
        assert!(github.is_published(10));
        assert!(!github.ran("HTTP DOWNLOAD"));
    }

    #[test]
    fn refuses_to_upload_or_publish_when_r2_bytes_fail_sha256_check() {
        let config = boss_config();
        let github = FakeGitHub::new("spinyfin/mono");
        let zip10 = b"expected bytes";
        let tampered = b"tampered bytes"; // same length, different sha256
        assert_eq!(zip10.len(), tampered.len());
        let e10 = manifest_entry(10, zip10);
        github.set_public_object(&format!("{ORIGIN}/{}", e10.zip_key), tampered);
        publish_manifest(&github, vec![e10]);

        github.add_release(FakeGitHub::release(
            10,
            "boss-v1.0.10",
            "Boss 1.0.10",
            true,
            "Notes 10\n",
        ));

        let err = mirror(&github, &config, Some("job-1")).expect_err("checksum mismatch must fail");
        assert!(err.to_string().contains("boss-v1.0.10"), "{err:#}");
        assert!(!github.is_published(10), "draft must stay unpublished");
        assert!(!github.ran("HTTP POST"), "tampered bytes must never be uploaded");
        let annotations = github.annotations();
        assert_eq!(annotations.len(), 1);
        assert_eq!(annotations[0].0, "warning");
        assert!(annotations[0].2.contains("boss-v1.0.10"));
    }

    #[test]
    fn fails_closed_when_github_omits_digest_and_annotates_unmirrored_versions() {
        let config = boss_config();
        let github = FakeGitHub::new("spinyfin/mono");
        let zip10 = b"zip ten";
        let zip11 = b"zip eleven";
        let e10 = manifest_entry(10, zip10);
        let e11 = manifest_entry(11, zip11);
        github.set_public_object(&format!("{ORIGIN}/{}", e10.zip_key), zip10);
        github.set_public_object(&format!("{ORIGIN}/{}", e11.zip_key), zip11);
        publish_manifest(&github, vec![e11, e10]);

        github.add_release(FakeGitHub::release(
            10,
            "boss-v1.0.10",
            "Boss 1.0.10",
            true,
            "Notes 10\n",
        ));
        github.add_release(FakeGitHub::release(
            11,
            "boss-v1.0.11",
            "Boss 1.0.11",
            true,
            "Notes 11\n",
        ));
        // 1.0.11 fails verification (no digest from GitHub); 1.0.10 succeeds,
        // and must NOT be marked latest because 1.0.11 is newer in the manifest.
        github.hide_digest("Boss-1.0.11.zip");

        let err = mirror(&github, &config, Some("job-1")).expect_err("missing digest must fail");
        assert!(err.to_string().contains("boss-v1.0.11"), "{err:#}");
        assert!(!github.is_published(11), "unverified 1.0.11 must remain a draft");
        assert!(github.is_published(10), "healthy 1.0.10 still gets mirrored");
        assert_eq!(github.edits_of(10).last().unwrap()["make_latest"], "false");

        let annotations = github.annotations();
        assert_eq!(annotations.len(), 1);
        assert_eq!(annotations[0].0, "warning");
        assert_eq!(annotations[0].1, "release-github-mirror");
        assert!(annotations[0].2.contains("boss-v1.0.11"));
        assert!(!annotations[0].2.contains("boss-v1.0.10"));
    }

    #[test]
    fn empty_manifest_404_is_a_clean_noop() {
        let config = boss_config();
        let github = FakeGitHub::new("spinyfin/mono");
        let report = mirror(&github, &config, Some("job-1")).expect("404 is empty manifest");
        assert_eq!(report, MirrorReport::default());
        assert!(github.annotations().is_empty());
    }
}
