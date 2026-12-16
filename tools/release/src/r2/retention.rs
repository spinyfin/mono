use std::collections::{HashMap, HashSet};

use anyhow::Result;
use r2_client::Store;

use super::manifest::{Manifest, version};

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
}
