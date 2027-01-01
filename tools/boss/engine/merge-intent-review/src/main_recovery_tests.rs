//! Main recovery past GitHub's 300-file JSON compare cap, observed through the
//! remediation diff: main evidence that absorbs an approved hunk removes it from
//! the diff, and rejected evidence leaves it in.

use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::remediation_diff::{self, RemediationDiff};
use crate::source::{SourceError, SourceFetcher};

const FEATURE: &str = "src/feature.rs";
const OTHER: &str = "src/other.rs";
const HUNK: &str = "@@ -1 +1 @@\n-old\n+approved";

fn text_section(path: &str) -> String {
    format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n{HUNK}\n")
}

fn binary_section(path: &str) -> String {
    format!("diff --git a/{path} b/{path}\nBinary files a/{path} and b/{path} differ\n")
}

fn unrelated(index: usize) -> String {
    format!("unrelated/{index}.txt")
}

fn compare_json(merge_base: &str, files: Vec<Value>) -> Value {
    json!({"merge_base_commit": {"sha": merge_base}, "files": files})
}

fn text_entry(path: &str) -> Value {
    json!({"filename": path, "status": "modified", "patch": HUNK, "additions": 1, "deletions": 1})
}

/// Approved changes in `pr_paths` that the repaired head no longer carries,
/// against a main range described by `inventory` (JSON) and `diff` (unified).
struct MainFetcher {
    pr_paths: Vec<&'static str>,
    inventory: Vec<Value>,
    diff: String,
    diff_requests: Mutex<Vec<(String, String)>>,
}

impl MainFetcher {
    /// A main range of more than 300 files whose PR sections sit beyond the cap.
    fn beyond_cap(pr_sections: &[(&'static str, String)]) -> Self {
        let mut diff: String = (0..430).map(|index| text_section(&unrelated(index))).collect();
        diff.extend(pr_sections.iter().map(|(_, section)| section.as_str()));
        Self {
            pr_paths: pr_sections.iter().map(|(path, _)| *path).collect(),
            inventory: (0..300).map(|index| json!({"filename": unrelated(index)})).collect(),
            diff,
            diff_requests: Mutex::default(),
        }
    }

    async fn remediation_diff(&self) -> RemediationDiff {
        remediation_diff::load_remediation_diff_with(self, "url", "approved", "repaired")
            .await
            .unwrap()
    }
}

#[async_trait]
impl SourceFetcher for MainFetcher {
    async fn metadata(&self, _: &str) -> Result<boss_github::pr_files::PrComparisonMetadata, SourceError> {
        Ok(boss_github::pr_files::PrComparisonMetadata::builder()
            .number(1)
            .title("Rebased PR")
            .base_repository("acme/widget")
            .head_repository("acme/widget")
            .head_ref_name("feature")
            .base_sha("newer-unincorporated-main")
            .head_sha("repaired")
            .changed_files(0)
            .build())
    }

    async fn compare(&self, _: &str, base: &str, head: &str) -> Result<Value, SourceError> {
        Ok(match head {
            "approved" => compare_json("base-old", self.pr_paths.iter().map(|path| text_entry(path)).collect()),
            "repaired" => compare_json("base-new", Vec::new()),
            "base-new" => {
                assert_eq!(base, "base-old");
                compare_json("base-old", self.inventory.clone())
            }
            other => panic!("unexpected head {other}"),
        })
    }

    async fn compare_diff(&self, _: &str, base: &str, head: &str) -> Result<String, SourceError> {
        self.diff_requests.lock().unwrap().push((base.into(), head.into()));
        Ok(self.diff.clone())
    }
}

#[tokio::test]
async fn pr_file_beyond_the_json_cap_is_recovered_at_the_repaired_merge_base() {
    let fetcher = MainFetcher::beyond_cap(&[(FEATURE, text_section(FEATURE))]);

    let diff = fetcher.remediation_diff().await;

    assert!(diff.is_empty(), "main absorbed the approved hunk: {diff:?}");
    assert_eq!(
        *fetcher.diff_requests.lock().unwrap(),
        vec![("base-old".to_owned(), "base-new".to_owned())]
    );
}

#[tokio::test]
async fn unified_diff_missing_a_known_inventory_file_is_not_used_as_evidence() {
    let mut fetcher = MainFetcher::beyond_cap(&[(FEATURE, text_section(FEATURE))]);
    // The PR file's own section survives, so using the partial diff would
    // absorb the hunk.
    fetcher.diff = fetcher.diff.replace(&text_section(&unrelated(299)), "");

    let diff = fetcher.remediation_diff().await;

    assert_eq!(diff.changed_files, vec![FEATURE.to_owned()]);
}

#[tokio::test]
async fn binary_pr_path_beyond_the_json_cap_is_recorded_like_one_within_it() {
    let beyond = MainFetcher::beyond_cap(&[(FEATURE, binary_section(FEATURE)), (OTHER, text_section(OTHER))]);
    let within = MainFetcher {
        pr_paths: vec![FEATURE, OTHER],
        inventory: vec![
            json!({"filename": FEATURE, "status": "modified", "sha": "blob", "additions": 0, "deletions": 0}),
            text_entry(OTHER),
        ],
        diff: binary_section(FEATURE),
        diff_requests: Mutex::default(),
    };

    let beyond = beyond.remediation_diff().await;

    // The text file is absorbed, so main was accepted as evidence; the binary
    // one cannot be.
    assert_eq!(beyond.changed_files, vec![FEATURE.to_owned()]);
    assert_eq!(beyond, within.remediation_diff().await);
}
