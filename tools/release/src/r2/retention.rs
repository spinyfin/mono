use std::collections::{HashMap, HashSet};

use anyhow::Result;
use r2_client::Store;

use super::manifest::{Manifest, Release, version};

/// Older releases kept beyond `keep` while their GitHub release is still a draft.
pub(crate) const MAX_EXTRA_WAITING_MIRROR: usize = 10;

/// Decides which releases stay in `boss/latest.json` and whether unlisted
/// objects may be deleted afterwards.
#[derive(Debug, Clone)]
pub(crate) enum RetentionPolicy {
    /// Mirror is disabled: keep the newest `keep` releases and no extras.
    KeepNewestOnly { keep: usize },
    /// Mirror is enabled and GitHub drafts were listed: keep the newest `keep`
    /// releases plus up to `max_extra` older releases whose GitHub release is
    /// still a draft. Older waiting drafts beyond `max_extra` are dropped with
    /// a warning.
    KeepWithPendingDrafts {
        keep: usize,
        max_extra: usize,
        draft_tags: HashSet<String>,
    },
    /// GitHub could not be queried for drafts: keep every intact entry in the
    /// manifest and skip bucket pruning for this run.
    SkipPruning,
}

impl RetentionPolicy {
    pub(crate) fn allows_pruning(&self) -> bool {
        !matches!(self, Self::SkipPruning)
    }
}

/// Applies `policy` to a list of releases already sorted newest-first.
pub(crate) fn apply(releases: &mut Vec<Release>, policy: &RetentionPolicy) {
    match policy {
        RetentionPolicy::SkipPruning => {}
        RetentionPolicy::KeepNewestOnly { keep } => {
            releases.truncate(*keep);
        }
        RetentionPolicy::KeepWithPendingDrafts {
            keep,
            max_extra,
            draft_tags,
        } => {
            if releases.len() <= *keep {
                return;
            }
            let tail = releases.split_off(*keep);
            let mut extra_kept = 0usize;
            for release in tail {
                if draft_tags.contains(&release.tag) {
                    if extra_kept < *max_extra {
                        releases.push(release);
                        extra_kept += 1;
                    } else {
                        eprintln!(
                            "warning: dropping R2 release {} ({}) beyond the {}+{} waiting-mirror limit; it will not be mirrored, and the next newer release deletes its GitHub draft and git tag",
                            release.version, release.tag, keep, max_extra
                        );
                    }
                }
            }
        }
    }
}

fn release_key(key: &str) -> Option<[u64; 3]> {
    let parts: Vec<_> = key.split('/').collect();
    if parts.len() != 4 || parts[0] != "boss" {
        return None;
    }
    let v = parts[1].strip_prefix('v')?;
    let parsed = version(v).ok()?;
    if parts[2].len() != 16
        || !parts[2]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let zip = format!("Boss-{v}.zip");
    (parts[3] == zip || parts[3] == format!("{zip}.sha256")).then_some(parsed)
}

pub(super) async fn prune(store: &impl Store, manifest: &Manifest, objects: &HashMap<String, u64>) -> Result<()> {
    let latest = manifest.latest()?;
    let retained: HashSet<_> = manifest
        .releases
        .iter()
        .flat_map(|r| [&r.zip_key, &r.sha256_key])
        .collect();
    for key in objects.keys() {
        if retained.contains(key) || key == super::manifest::KEY {
            continue;
        }
        match release_key(key) {
            Some(v) if v <= latest => store.delete(key).await?,
            Some(_) => {}
            None => eprintln!("warning: retaining unrecognized R2 key {key:?}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::r2::manifest::keys;

    fn release(patch: u64) -> Release {
        let ver = format!("1.0.{patch}");
        let sha256 = format!("{patch:064x}");
        let (zip_key, sha256_key) = keys(&ver, &sha256);
        Release {
            version: ver.clone(),
            tag: format!("boss-v{ver}"),
            commit: "a".repeat(40),
            published_at: "2026-12-15T00:00:00Z".into(),
            zip_key,
            sha256_key,
            size: patch,
            sha256,
            notes_url: String::new(),
            notes: String::new(),
        }
    }

    #[test]
    fn retention_matches_only_complete_release_keys() {
        assert_eq!(
            release_key("boss/v1.2.3/0123456789abcdef/Boss-1.2.3.zip.sha256"),
            Some([1, 2, 3])
        );
        for key in [
            "boss/v1.2.3/0123456789abcdef/Boss-1.2.4.zip",
            "boss/v1.2.3/0123456789abcdef/Boss-1.2.3.zip/extra",
            "boss/preflight/test",
            "other/v1.2.3/0123456789abcdef/Boss-1.2.3.zip",
            "boss/v1.02.3/0123456789abcdef/Boss-1.02.3.zip",
        ] {
            assert!(release_key(key).is_none(), "{key}");
        }
    }

    #[test]
    fn keeps_newest_plus_up_to_ten_older_waiting_drafts() {
        // 33 releases, newest first: 33 down to 1.
        let mut releases: Vec<_> = (1..=33).rev().map(release).collect();
        // Every older release except 10 is still a draft on GitHub (12 drafts in tail).
        let draft_tags: HashSet<String> = (1..=13)
            .filter(|&patch| patch != 10)
            .map(|patch| format!("boss-v1.0.{patch}"))
            .collect();

        apply(
            &mut releases,
            &RetentionPolicy::KeepWithPendingDrafts {
                keep: 20,
                max_extra: MAX_EXTRA_WAITING_MIRROR,
                draft_tags,
            },
        );

        let kept: Vec<String> = releases.into_iter().map(|r| r.version).collect();
        // Newest 20: 33..=14; plus newest 10 waiting drafts in tail: 13, 12, 11, 9, 8, 7, 6, 5, 4, 3.
        // 10 was already published; 2 and 1 exceed the 10-extra cap and are dropped.
        let mut expected: Vec<String> = (14..=33).rev().map(|p| format!("1.0.{p}")).collect();
        expected.extend(
            [13, 12, 11, 9, 8, 7, 6, 5, 4, 3]
                .into_iter()
                .map(|p| format!("1.0.{p}")),
        );
        assert_eq!(kept, expected);
    }

    #[test]
    fn mirror_off_keeps_only_the_base_count() {
        let mut releases: Vec<_> = (1..=25).rev().map(release).collect();
        apply(&mut releases, &RetentionPolicy::KeepNewestOnly { keep: 20 });
        assert_eq!(releases.len(), 20);
        assert_eq!(releases.first().unwrap().version, "1.0.25");
        assert_eq!(releases.last().unwrap().version, "1.0.6");
    }

    #[test]
    fn skip_pruning_preserves_every_release_when_github_is_unavailable() {
        let mut releases: Vec<_> = (1..=25).rev().map(release).collect();
        apply(&mut releases, &RetentionPolicy::SkipPruning);
        assert_eq!(releases.len(), 25);
        assert!(!RetentionPolicy::SkipPruning.allows_pruning());
    }
}
