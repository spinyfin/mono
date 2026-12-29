//! Integration tests for R2-manifest-aware `prepare` and draft recovery.
//!
//! Kept in its own test module so `commands.rs` and `draft_recovery.rs` stay
//! compact while covering the full interaction between `boss/latest.json`,
//! GitHub drafts, `BOSS_RELEASE_R2=0`, skip decisions, and changelog boundaries.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tempfile::{TempDir, tempdir};

use crate::commands::{PrepareOutcome, PrepareRequest, prepare};
use crate::draft_claim::DraftClaim;
use crate::fake_github::{FakeGitHub, NOW};
use crate::r2::{Manifest, Release, manifest};
use crate::{Command, CommandOutput, CommandRunner, ReleaseConfig, RunnerError};

const ORIGIN: &str = "https://downloads.dubh.dev";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OLD_COMMIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OLDER_COMMIT: &str = "cccccccccccccccccccccccccccccccccccccccc";

fn boss_r2_config() -> ReleaseConfig {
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

[recovery]
in_flight_minutes = 0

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

fn r2_entry(patch: u64, commit: &str) -> Release {
    let version = format!("1.0.{patch}");
    let sha256 = format!("{patch:064x}");
    let (zip_key, sha256_key) = manifest::keys(&version, &sha256);
    Release {
        version: version.clone(),
        tag: format!("boss-v{version}"),
        commit: commit.to_owned(),
        published_at: "2026-12-15T21:00:00Z".into(),
        zip_key,
        sha256_key,
        size: 1024,
        sha256,
        notes_url: format!("https://github.com/spinyfin/mono/releases/tag/boss-v{version}"),
        notes: format!("Notes {version}\n"),
    }
}

struct R2Forge {
    repo_dir: TempDir,
    github: FakeGitHub,
    tags: RefCell<HashMap<String, String>>,
    ancestors: Vec<String>,
    diff_files: HashMap<(String, String), Vec<String>>,
    head: String,
    calls: RefCell<Vec<String>>,
}

impl R2Forge {
    fn new(head: &str) -> Self {
        Self {
            repo_dir: tempdir().expect("tempdir"),
            github: FakeGitHub::new("spinyfin/mono"),
            tags: RefCell::new(HashMap::new()),
            ancestors: Vec::new(),
            diff_files: HashMap::new(),
            head: head.to_owned(),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn published(self, patch: u64, commit: &str) -> Self {
        let tag = format!("boss-v1.0.{patch}");
        self.github.add_release(FakeGitHub::release(
            patch,
            &tag,
            &format!("Boss 1.0.{patch}"),
            false,
            "notes",
        ));
        self.tags.borrow_mut().insert(tag, commit.to_owned());
        self
    }

    fn draft(self, patch: u64, commit: &str) -> Self {
        let tag = format!("boss-v1.0.{patch}");
        let claim = DraftClaim {
            claimed_at: NOW - 7200,
            scheduled_resumes: 0,
            tag: Some(tag.clone()),
            build_url: None,
        };
        self.github.add_release(FakeGitHub::release(
            patch,
            &tag,
            &format!("Boss 1.0.{patch}"),
            true,
            &claim.write_into("notes"),
        ));
        self.tags.borrow_mut().insert(tag, commit.to_owned());
        self
    }

    fn manifest(self, entries: Vec<Release>) -> Self {
        let manifest = Manifest {
            releases: entries,
            ..Manifest::empty()
        };
        self.github.set_public_object(
            &format!("{ORIGIN}/boss/latest.json"),
            serde_json::to_vec(&manifest).expect("manifest json"),
        );
        self
    }

    fn fail_manifest(self, message: &str) -> Self {
        self.github
            .fail_public_url(&format!("{ORIGIN}/boss/latest.json"), message);
        self
    }

    fn behind_head(mut self, commit: &str) -> Self {
        self.ancestors.push(commit.to_owned());
        self
    }

    fn diff(mut self, from: &str, to: &str, files: &[&str]) -> Self {
        self.diff_files.insert(
            (from.to_owned(), to.to_owned()),
            files.iter().map(|s| (*s).to_owned()).collect(),
        );
        self
    }

    fn ran(&self, prefix: &str) -> bool {
        self.calls.borrow().iter().any(|call| call.starts_with(prefix))
    }

    fn release_create_call(&self) -> Option<String> {
        self.calls
            .borrow()
            .iter()
            .find(|call| call.starts_with("gh release create"))
            .cloned()
    }
}

fn ok(stdout: &str) -> std::result::Result<CommandOutput, RunnerError> {
    Ok(CommandOutput {
        success: true,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    })
}

fn fails(stderr: &str) -> std::result::Result<CommandOutput, RunnerError> {
    Ok(CommandOutput {
        success: false,
        stdout: String::new(),
        stderr: stderr.to_owned(),
    })
}

impl CommandRunner for R2Forge {
    fn fetch_public_bytes(&self, url: &str) -> std::result::Result<Option<Vec<u8>>, RunnerError> {
        self.github.fetch_public_bytes(url)
    }
}

impl release_process::CommandRunner for R2Forge {
    fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError> {
        let line = std::iter::once(command.program.as_str())
            .chain(command.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        self.calls.borrow_mut().push(line.clone());
        let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
        match (command.program.as_str(), args.as_slice()) {
            ("git", ["fetch", "--tags", ..]) | ("git", ["fetch", "--unshallow", ..]) => ok(""),
            ("git", ["rev-parse", "--show-toplevel"]) => ok(&format!("{}\n", self.repo_dir.path().display())),
            ("git", ["rev-parse", "HEAD"]) => ok(&format!("{}\n", self.head)),
            ("git", ["rev-parse", "--is-shallow-repository"]) => ok("false\n"),
            ("git", ["rev-parse", "--verify", refname]) => {
                let tag = refname.strip_prefix("refs/tags/").unwrap_or(refname);
                if self.tags.borrow().contains_key(tag) {
                    ok("exists\n")
                } else {
                    fails("not found")
                }
            }
            ("git", ["ls-remote", "--tags", "origin", _]) => {
                let out: String = self
                    .tags
                    .borrow()
                    .iter()
                    .map(|(tag, sha)| format!("{sha}\trefs/tags/{tag}\n"))
                    .collect();
                ok(&out)
            }
            ("git", ["rev-list", "-n", "1", tag]) => match self.tags.borrow().get(*tag) {
                Some(sha) => ok(&format!("{sha}\n")),
                None => fails("unknown revision"),
            },
            ("git", ["diff", "--name-only", range]) => {
                let (from, to) = range.split_once("..").expect("diff range");
                let files = self
                    .diff_files
                    .get(&(from.to_owned(), to.to_owned()))
                    .cloned()
                    .unwrap_or_default();
                ok(&files.join("\n"))
            }
            ("git", ["merge-base", commit, _]) => {
                if self.ancestors.iter().any(|c| c == commit) {
                    ok(&format!("{commit}\n"))
                } else {
                    ok("0000000000000000000000000000000000000000\n")
                }
            }
            ("git", ["tag", "-d", tag]) => {
                self.tags.borrow_mut().remove(*tag);
                ok("")
            }
            ("git", ["tag", tag, sha]) => {
                self.tags.borrow_mut().insert((*tag).to_owned(), (*sha).to_owned());
                ok("")
            }
            ("git", ["push", "origin", refspec]) => {
                if let Some(tag) = refspec.strip_prefix(":refs/tags/") {
                    self.tags.borrow_mut().remove(tag);
                }
                ok("")
            }
            ("gh", ["release", "create", tag, ..]) => {
                self.github.add_release(FakeGitHub::release(
                    999,
                    tag,
                    &format!("Boss {}", tag.trim_start_matches("boss-v")),
                    true,
                    "created",
                ));
                ok("")
            }
            ("gh", _) | ("buildkite-agent", _) => self.github.run(command),
            _ => panic!("unexpected command in R2Forge: {line}"),
        }
    }

    fn sleep(&self, _duration: Duration) {}

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(NOW)
    }
}

#[test]
fn prepare_skips_head_when_listed_in_r2_manifest_and_never_resumes_its_draft() {
    let config = boss_r2_config();
    // 1.0.9 is published on GitHub; 1.0.10 shipped on R2 for HEAD, still a GitHub draft.
    let forge = R2Forge::new(HEAD)
        .published(9, OLD_COMMIT)
        .draft(10, HEAD)
        .manifest(vec![r2_entry(10, HEAD), r2_entry(9, OLD_COMMIT)]);

    for (trigger, resume_draft) in [("schedule", false), ("ui", false), ("schedule", true)] {
        let outcome = prepare(
            &forge,
            &config,
            PrepareRequest {
                trigger_source: trigger,
                buildkite_job_id: Some("job-1"),
                build_url: None,
                resume_draft,
                r2_enabled: true,
            },
        )
        .expect("prepare succeeds");
        assert_eq!(
            outcome,
            PrepareOutcome::Skipped,
            "trigger={trigger} resume={resume_draft}"
        );
    }
    // Draft 10 must never be edited, resumed, or deleted.
    assert!(forge.github.edits_of(10).is_empty());
    assert!(!forge.ran("gh release create"));
    assert!(!forge.ran("gh api -X DELETE"));
    assert!(forge.github.release_by_id(10).expect("draft kept").draft);
}

#[test]
fn prepare_never_deletes_shipped_drafts_but_still_abandons_unshipped_drafts_and_starts_notes_from_r2() {
    let config = boss_r2_config();
    // 1.0.8 published on GitHub; 1.0.9 is an unshipped failed draft;
    // 1.0.10 shipped on R2 (still a GitHub draft waiting for mirror).
    // HEAD has new Boss changes on top of 1.0.10.
    let forge = R2Forge::new(HEAD)
        .published(8, OLDER_COMMIT)
        .draft(9, OLDER_COMMIT)
        .draft(10, OLD_COMMIT)
        .behind_head(OLDER_COMMIT)
        .behind_head(OLD_COMMIT)
        .diff(OLD_COMMIT, HEAD, &["tools/boss/src/main.rs"])
        .manifest(vec![r2_entry(10, OLD_COMMIT), r2_entry(8, OLDER_COMMIT)]);

    let outcome = prepare(
        &forge,
        &config,
        PrepareRequest {
            trigger_source: "schedule",
            buildkite_job_id: Some("job-1"),
            build_url: None,
            resume_draft: false,
            r2_enabled: true,
        },
    )
    .expect("prepare cuts 1.0.11");

    assert_eq!(
        outcome,
        PrepareOutcome::Created {
            tag: "boss-v1.0.11".to_owned()
        }
    );
    // Release notes start from R2's 1.0.10, not GitHub's older 1.0.8.
    let create = forge.release_create_call().expect("created draft");
    assert!(
        create.contains("--notes-start-tag boss-v1.0.10"),
        "expected notes_start_tag boss-v1.0.10, got: {create}"
    );
    // Shipped draft 1.0.10 is untouched; unshipped draft 1.0.9 was abandoned and deleted.
    assert!(forge.github.release_by_id(10).is_some(), "shipped draft must survive");
    assert!(forge.github.edits_of(10).is_empty(), "shipped draft must not be edited");
    assert!(
        forge.github.release_by_id(9).is_none(),
        "unshipped draft must be deleted"
    );
}

#[test]
fn prepare_scheduled_change_detection_uses_r2_latest_commit() {
    let config = boss_r2_config();
    // 1.0.10 shipped on R2 at OLD_COMMIT; only docs changed since OLD_COMMIT.
    // (If prepare mistakenly diffed from GitHub's 1.0.9 at OLDER_COMMIT, it would
    // see Boss changes from 1.0.10 and cut a duplicate release.)
    let forge = R2Forge::new(HEAD)
        .published(9, OLDER_COMMIT)
        .draft(10, OLD_COMMIT)
        .diff(OLD_COMMIT, HEAD, &["docs/readme.md"])
        .diff(OLDER_COMMIT, HEAD, &["tools/boss/src/main.rs"])
        .manifest(vec![r2_entry(10, OLD_COMMIT)]);

    let outcome = prepare(
        &forge,
        &config,
        PrepareRequest {
            trigger_source: "schedule",
            buildkite_job_id: Some("job-1"),
            build_url: None,
            resume_draft: false,
            r2_enabled: true,
        },
    )
    .expect("prepare succeeds");

    assert_eq!(outcome, PrepareOutcome::Skipped);
    assert!(!forge.ran("gh release create"));
}

#[test]
fn prepare_uses_github_when_github_is_newer_than_r2_manifest() {
    let config = boss_r2_config();
    // BOSS_RELEASE_R2=0 published 1.0.11 directly on GitHub while R2 still ends at 1.0.10.
    let forge = R2Forge::new(HEAD)
        .published(11, HEAD)
        .published(10, OLD_COMMIT)
        .manifest(vec![r2_entry(10, OLD_COMMIT)]);

    let outcome = prepare(
        &forge,
        &config,
        PrepareRequest {
            trigger_source: "ui",
            buildkite_job_id: Some("job-1"),
            build_url: None,
            resume_draft: false,
            r2_enabled: true,
        },
    )
    .expect("prepare succeeds");

    assert_eq!(outcome, PrepareOutcome::Skipped);
}

#[test]
fn prepare_stops_when_r2_manifest_is_unreadable_and_r2_is_enabled() {
    let config = boss_r2_config();
    let forge = R2Forge::new(HEAD)
        .published(9, OLD_COMMIT)
        .draft(10, HEAD)
        .fail_manifest("HTTP 503");

    let err = prepare(
        &forge,
        &config,
        PrepareRequest {
            trigger_source: "schedule",
            buildkite_job_id: Some("job-1"),
            build_url: None,
            resume_draft: false,
            r2_enabled: true,
        },
    )
    .expect_err("unreadable R2 manifest must stop prepare when R2 is on");
    assert!(
        format!("{err:#}").contains("could not read R2 release manifest"),
        "{err:#}"
    );
    assert!(forge.github.edits_of(10).is_empty());
    assert!(!forge.ran("gh api -X DELETE"));
}

#[test]
fn prepare_with_r2_disabled_still_protects_shipped_drafts_when_manifest_is_readable() {
    let config = boss_r2_config();
    // BOSS_RELEASE_R2=0 stops writes, not reads: a draft already shipped on R2 must
    // still not be deleted or resumed while R2 is readable.
    let forge = R2Forge::new(HEAD)
        .published(9, OLDER_COMMIT)
        .draft(10, OLD_COMMIT)
        .behind_head(OLD_COMMIT)
        .manifest(vec![r2_entry(10, OLD_COMMIT)]);

    let outcome = prepare(
        &forge,
        &config,
        PrepareRequest {
            trigger_source: "ui",
            buildkite_job_id: Some("job-1"),
            build_url: None,
            resume_draft: false,
            r2_enabled: false,
        },
    )
    .expect("prepare cuts 1.0.11 via GitHub fallback");

    assert_eq!(
        outcome,
        PrepareOutcome::Created {
            tag: "boss-v1.0.11".to_owned()
        }
    );
    assert!(
        forge.github.release_by_id(10).is_some(),
        "R2-shipped draft must still be protected when BOSS_RELEASE_R2=0"
    );
    assert!(!forge.ran("gh api -X DELETE"));
}

/// Runs the `BOSS_RELEASE_R2=0` fallback for every trigger against an
/// unreadable manifest, and checks that the existing draft is left as it was.
fn assert_fallback_leaves_draft_alone(forge: impl Fn() -> R2Forge) {
    let config = boss_r2_config();
    for (trigger, resume_draft) in [("schedule", false), ("ui", false), ("schedule", true)] {
        let forge = forge().fail_manifest("DNS failure");
        let before = format!("{:?}", forge.github.release_by_id(10));

        let outcome = prepare(
            &forge,
            &config,
            PrepareRequest {
                trigger_source: trigger,
                buildkite_job_id: Some("job-1"),
                build_url: None,
                resume_draft,
                r2_enabled: false,
            },
        )
        .expect("dead R2 must not block BOSS_RELEASE_R2=0 fallback");

        assert_eq!(
            outcome,
            PrepareOutcome::Created {
                tag: "boss-v1.0.11".to_owned()
            }
        );
        assert_eq!(format!("{:?}", forge.github.release_by_id(10)), before);
        assert!(forge.github.edits_of(10).is_empty());
        assert!(!forge.ran("git push origin :refs/tags/"));
        assert!(!forge.github.calls().iter().any(|call| call.contains("DELETE")));
    }
}

#[test]
fn prepare_with_r2_disabled_and_unreadable_manifest_leaves_a_draft_at_head_alone() {
    assert_fallback_leaves_draft_alone(|| {
        R2Forge::new(HEAD)
            .published(9, OLD_COMMIT)
            .draft(10, HEAD)
            .behind_head(OLD_COMMIT)
            .diff(OLD_COMMIT, HEAD, &["tools/boss/engine/core/src/lib.rs"])
    });
}

#[test]
fn prepare_with_r2_disabled_and_unreadable_manifest_leaves_an_ancestor_draft_alone() {
    assert_fallback_leaves_draft_alone(|| {
        R2Forge::new(HEAD)
            .published(9, OLDER_COMMIT)
            .draft(10, OLD_COMMIT)
            .behind_head(OLD_COMMIT)
            .behind_head(OLDER_COMMIT)
            .diff(OLDER_COMMIT, HEAD, &["tools/boss/engine/core/src/lib.rs"])
    });
}

#[test]
fn prepare_with_r2_disabled_warns_and_continues_when_r2_manifest_is_unreadable() {
    let config = boss_r2_config();
    let forge = R2Forge::new(HEAD).published(9, OLD_COMMIT).fail_manifest("DNS failure");

    let outcome = prepare(
        &forge,
        &config,
        PrepareRequest {
            trigger_source: "ui",
            buildkite_job_id: Some("job-1"),
            build_url: None,
            resume_draft: false,
            r2_enabled: false,
        },
    )
    .expect("dead R2 must not block BOSS_RELEASE_R2=0 fallback");

    assert_eq!(
        outcome,
        PrepareOutcome::Created {
            tag: "boss-v1.0.10".to_owned()
        }
    );
}
