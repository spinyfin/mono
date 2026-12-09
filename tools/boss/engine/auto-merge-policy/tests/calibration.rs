//! Frozen GitHub inventory replay; missing historical facts stay unknown.
use boss_auto_merge_policy::{Inventory, Policy, Reason, Verdict};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    number: u64,
    inventory: Inventory,
}

#[test]
fn replay_size_distribution() {
    // Tuples are PR number, changed files, additions, deletions.
    let rows: Vec<[u64; 4]> =
        serde_json::from_slice(include_bytes!("../fixtures/size-distribution-2026-12-08.json")).unwrap();
    assert_eq!(rows.len(), 983);
    assert_eq!(rows.iter().filter(|r| r[1] == 0).count(), 1);
    assert_eq!(rows.iter().filter(|r| r[1] > 8).count(), 622);
    assert_eq!(rows.iter().filter(|r| r[2] + r[3] > 200).count(), 779);
    assert_eq!(rows.iter().filter(|r| r[1] > 8 && r[2] + r[3] > 200).count(), 608);
    let mut size_pass: Vec<_> = rows
        .iter()
        .filter(|r| (1..=8).contains(&r[1]) && r[2] + r[3] <= 200)
        .map(|r| r[0])
        .collect();
    let samples = samples();
    let mut inventory_ids: Vec<_> = samples.iter().map(|s| s.number).collect();
    size_pass.sort();
    inventory_ids.sort();
    assert_eq!(size_pass, inventory_ids);
    let mut files: Vec<_> = rows.iter().map(|r| r[1]).collect();
    let mut lines: Vec<_> = rows.iter().map(|r| r[2] + r[3]).collect();
    files.sort();
    lines.sort();
    for (percentile, file_count, line_count) in [
        (25, 6, 268),
        (50, 12, 674),
        (75, 22, 1682),
        (90, 29, 3029),
        (95, 30, 4140),
    ] {
        let index = (rows.len() * percentile).div_ceil(100) - 1;
        assert_eq!(files[index], file_count);
        assert_eq!(lines[index], line_count);
    }
}

#[test]
fn replay_recent_inventories() {
    let policy = Policy::parse(Some(include_bytes!("../../../../../BOSS_AUTO_MERGE.json"))).unwrap();
    let samples = samples();
    let mut counts = BTreeMap::<String, usize>::new();
    let mut potential = Vec::new();
    for sample in &samples {
        assert_eq!(sample.inventory.reported_files, sample.inventory.files.len() as u64);
        let evaluation = policy.evaluate_inventory(&sample.inventory);
        assert_eq!(evaluation.verdict, Verdict::ManualRequired);
        let mut path_size_fail = false;
        let mut unique = std::collections::BTreeSet::new();
        for reason in evaluation.reasons {
            let key = match reason {
                Reason::IncompleteInventory => "incomplete_inventory",
                Reason::IncompletePatch(_) => "incomplete_patch",
                Reason::UnsupportedFileKind(_) => "unknown_file_kind",
                Reason::DeniedPath(_) => {
                    path_size_fail = true;
                    "denied_path"
                }
                Reason::UnlistedPath(_) => {
                    path_size_fail = true;
                    "unlisted_path"
                }
                Reason::UnsupportedChange(_) => {
                    path_size_fail = true;
                    "unsupported_change"
                }
                other => panic!("unexpected calibration exclusion: {other:?}"),
            };
            unique.insert(key);
        }
        for key in unique {
            *counts.entry(key.into()).or_default() += 1;
        }
        if !path_size_fail {
            potential.push(sample.number);
        }
    }
    println!("policy digest: {}", policy.digest());
    println!("inventory count: {}", samples.len());
    println!("exclusions (overlapping): {counts:?}");
    println!("size/path/change-only matches: {potential:?}");
    assert_eq!(samples.len(), 189);
    assert_eq!(
        counts,
        BTreeMap::from([
            ("denied_path".into(), 141),
            ("incomplete_inventory".into(), 189),
            ("incomplete_patch".into(), 189),
            ("unknown_file_kind".into(), 189),
            ("unlisted_path".into(), 65),
            ("unsupported_change".into(), 2),
        ])
    );
    assert_eq!(
        potential,
        [
            4452, 4393, 4372, 4352, 4327, 4293, 4266, 4245, 4221, 4210, 4209, 4205, 4196, 4143, 4113, 4079, 3990, 3931,
            3892, 3698, 3542, 3540
        ]
    );
}

fn samples() -> Vec<Sample> {
    [
        include_bytes!("../fixtures/calibration-2026-12-08-part1.json").as_slice(),
        include_bytes!("../fixtures/calibration-2026-12-08-part2.json").as_slice(),
        include_bytes!("../fixtures/calibration-2026-12-08-part3.json").as_slice(),
        include_bytes!("../fixtures/calibration-2026-12-08-part4.json").as_slice(),
    ]
    .into_iter()
    .flat_map(|bytes| serde_json::from_slice::<Vec<Sample>>(bytes).unwrap())
    .collect()
}
