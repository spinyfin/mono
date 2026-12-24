//! `boss capture` driven as a subprocess against an isolated engine with a
//! scripted capture fleet and a real jj workspace.
//!
//! The engine crate's own capture fake is compiled into a separate test-only
//! build of that crate, so its trait is not the one this engine links.

mod capture {
    pub mod runtime;
    pub mod workspace;
}

use std::os::unix::fs::PermissionsExt as _;

use anyhow::Result;
use capture::runtime::{self, Mode};
use capture::workspace::Fixture;
use serde_json::Value;

fn manifest_path(manifest: &Value, name: &str) -> Option<String> {
    manifest["artifacts"]
        .as_array()?
        .iter()
        .find(|artifact| artifact["name"] == name)?["path"]
        .as_str()
        .map(str::to_owned)
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_source_is_pinned_and_verified_results_are_saved() -> Result<()> {
    let fixture = Fixture::new().await?;

    // Only `main` is pushed: the default branch is never guessed.
    let run = fixture.boss(&["capture"]).await?;
    assert_eq!(run.code, 2, "{run:?}");
    assert!(run.stderr.contains("no pushed branch"), "{run:?}");

    fixture.push_run_branch();
    let run = fixture
        .boss(&["capture", "--appearance", "dark", "--size", "800x600"])
        .await?;
    assert_eq!(run.code, 0, "{run:?}");
    let manifest = run.manifest()?;
    assert_eq!(manifest["state"], "succeeded");
    assert_eq!(manifest["cleanup_verified"], true);
    assert_eq!(manifest["resolved"]["commit_sha"], fixture.base.as_str());
    assert_eq!(manifest["resolved"]["source"], "remote");
    let id = manifest["request_id"].as_str().unwrap();
    for phase in ["resolving", "waiting for host", "downloading"] {
        assert!(run.stderr.contains(phase), "{phase}: {run:?}");
    }
    assert!(run.stderr.contains(id), "{run:?}");

    let dir = fixture.path().join(".boss-captures").join(id);
    assert_eq!(std::fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
    let image = manifest_path(&manifest, "default.png").expect("image in manifest");
    assert_eq!(std::fs::read(&image)?, runtime::png());
    assert!(manifest_path(&manifest, "capture.log").is_some());
    let written: Value = serde_json::from_slice(&std::fs::read(dir.join("manifest.json"))?)?;
    assert_eq!(written, manifest);
    let plan = fixture.runtime.last_submission().plan;
    assert!(plan.contains("--capture-appearance=dark") && plan.contains("--capture-size=800x600"));

    // Saved results are ignored by jj, so they are not local changes.
    let again = fixture.boss(&["capture", "--source", "workspace"]).await?;
    assert_eq!(again.code, 0, "{again:?}");
    assert!(again.stderr.contains("no changes"), "{again:?}");
    assert!(fixture.runtime.last_submission().entries.is_empty());

    // An edit is never silently left out of a remote capture.
    std::fs::write(fixture.path().join("a.txt"), "edited\n")?;
    let run = fixture.boss(&["capture"]).await?;
    assert_eq!(run.code, 3, "{run:?}");
    assert!(run.stderr.contains("LOCAL_CHANGES_NOT_INCLUDED"), "{run:?}");
    let pinned = fixture.boss(&["capture", "--commit", &fixture.base]).await?;
    assert_eq!(pinned.code, 0, "{pinned:?}");
    assert_eq!(fixture.runtime.submission_count(), 3);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_source_sends_exactly_the_working_copy_changes() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = fixture.path();
    std::fs::write(root.join("a.txt"), "edited\n")?;
    std::fs::remove_file(root.join("b.txt"))?;
    std::fs::rename(root.join("c.txt"), root.join("renamed.txt"))?;
    std::fs::create_dir(root.join("dir"))?;
    std::fs::write(root.join("dir/run.sh"), "#!/bin/sh\n")?;
    std::fs::set_permissions(root.join("dir/run.sh"), std::fs::Permissions::from_mode(0o755))?;
    std::os::unix::fs::symlink("../a.txt", root.join("dir/link"))?;

    // The engine checks the upload against this workspace before accepting it.
    let run = fixture.boss(&["capture", "--source", "workspace"]).await?;
    assert_eq!(run.code, 0, "{run:?}");
    let manifest = run.manifest()?;
    assert_eq!(manifest["resolved"]["source"], "workspace");
    assert_eq!(manifest["resolved"]["commit_sha"], fixture.base.as_str());
    assert_eq!(manifest["resolved"]["tree_digest"].as_str().map(str::len), Some(64));
    assert!(run.stderr.contains("uploading"), "{run:?}");
    let digest = manifest["resolved"]["tree_digest"].as_str().unwrap();
    let source = format!("source: base {} overlay {digest}", fixture.base);
    assert!(run.stderr.contains(&source), "{run:?}");

    let mut entries = fixture.runtime.last_submission().entries;
    entries.sort();
    let expected = [
        ("a.txt", "file edited\n"),
        ("b.txt", "deleted"),
        ("c.txt", "deleted"),
        ("dir/link", "symlink ../a.txt"),
        ("dir/run.sh", "executable #!/bin/sh\n"),
        ("renamed.txt", "file c\n"),
    ];
    assert_eq!(
        entries,
        expected.map(|(path, change)| (path.to_owned(), change.to_owned()))
    );

    // A snapshot that only deletes has no bytes to upload.
    fixture.jj(&["restore"]);
    std::fs::remove_file(root.join("b.txt"))?;
    let run = fixture.boss(&["capture", "--source", "workspace"]).await?;
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(
        fixture.runtime.last_submission().entries,
        [("b.txt".to_owned(), "deleted".to_owned())]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn unsafe_workspace_content_is_refused_before_submission() -> Result<()> {
    let fixture = Fixture::new().await?;
    let link = fixture.path().join("escape");
    for target in ["../outside", "/etc/hosts"] {
        std::os::unix::fs::symlink(target, &link)?;
        let run = fixture.boss(&["capture", "--source", "workspace"]).await?;
        assert_eq!(run.code, 3, "{target}: {run:?}");
        std::fs::remove_file(&link)?;
    }

    // A conflicted working copy.
    fixture.jj(&["new", "@-", "-m", "one"]);
    std::fs::write(fixture.path().join("a.txt"), "one\n")?;
    fixture.jj(&["bookmark", "create", "one", "-r", "@"]);
    fixture.jj(&["new", "@-", "-m", "two"]);
    std::fs::write(fixture.path().join("a.txt"), "two\n")?;
    fixture.jj(&["new", "one", "@"]);
    let run = fixture.boss(&["capture", "--source", "workspace"]).await?;
    assert_eq!(run.code, 3, "{run:?}");
    assert!(run.stderr.contains("conflict"), "{run:?}");

    fixture.check_out_submodule()?;
    let run = fixture.boss(&["capture", "--source", "workspace"]).await?;
    assert_eq!(run.code, 3, "{run:?}");
    assert!(
        run.stderr.contains("`sub`") && run.stderr.contains("submodule"),
        "{run:?}"
    );

    let outside = fixture.boss(&["capture", "--out-dir", "../elsewhere"]).await?;
    assert_eq!(outside.code, 2, "{outside:?}");
    let not_a_worker = fixture.boss_without_run_id(&["capture"]).await?;
    assert_eq!(not_a_worker.code, 7, "{not_a_worker:?}");
    assert_eq!(fixture.runtime.submission_count(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn job_outcomes_map_to_documented_exit_codes() -> Result<()> {
    let fixture = Fixture::new().await?;
    let submit = ["capture", "--commit", &fixture.base];
    for (mode, code, needle) in [
        (Mode::FailPreparing, 3, "preparing the source failed"),
        (Mode::FailBuilding, 4, "build.log"),
        (Mode::FailCapturing, 5, "the capture failed"),
        (Mode::MissingImage, 5, "default.png"),
        (Mode::Busy, 6, "No local app was launched"),
        (Mode::NotConfigured, 7, "not installed"),
        (Mode::Unclean, 8, "cleanup is not verified"),
        (Mode::OutcomeUnknown, 8, "boss capture status"),
    ] {
        fixture.runtime.set_mode(mode);
        let run = fixture.boss(&submit).await?;
        assert_eq!(run.code, code, "{mode:?}: {run:?}");
        assert!(run.stderr.contains(needle), "{mode:?}: {run:?}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn local_fallback_needs_engine_authorization_and_an_installed_runner() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.runtime.set_mode(Mode::Unavailable);
    let submit = ["capture", "--commit", &fixture.base];
    let run = fixture.boss(&submit).await?;
    assert_eq!(run.code, 6, "{run:?}");
    let id = run.manifest()?["request_id"].as_str().unwrap().to_owned();
    assert!(run.stderr.contains(&format!("--after-unavailable {id}")), "{run:?}");

    let local = |id: &str| {
        let mut args = submit.map(str::to_owned).to_vec();
        args.extend(["--local", "--after-unavailable", id].map(str::to_owned));
        args
    };
    let owned = local(&id);
    let run = fixture
        .boss(&owned.iter().map(String::as_str).collect::<Vec<_>>())
        .await?;
    assert_eq!(run.code, 7, "{run:?}");
    assert!(run.stderr.contains("WARNING"), "{run:?}");
    assert!(run.stderr.contains("No usable runner is installed"), "{run:?}");

    // A request the engine never saw fail authorizes nothing.
    let other = local("00000000-0000-4000-8000-000000000000");
    let run = fixture
        .boss(&other.iter().map(String::as_str).collect::<Vec<_>>())
        .await?;
    assert_eq!(run.code, 6, "{run:?}");
    assert!(!run.stderr.contains("WARNING"), "{run:?}");

    let run = fixture
        .boss(&[
            "capture",
            "--source",
            "workspace",
            "--local",
            "--after-unavailable",
            &id,
        ])
        .await?;
    assert_eq!(run.code, 2, "{run:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_download_leaves_no_file_and_wait_recovers_it() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.runtime.fail_downloads(2);
    let run = fixture.boss(&["capture", "--commit", &fixture.base]).await?;
    assert_eq!(run.code, 8, "{run:?}");
    let manifest = run.manifest()?;
    let id = manifest["request_id"].as_str().unwrap().to_owned();
    let dir = fixture.path().join(".boss-captures").join(&id);
    let mut names: Vec<_> = std::fs::read_dir(&dir)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<_>>()?;
    names.sort();
    assert_eq!(names, [".gitignore", "manifest.json"]);

    let run = fixture.boss(&["capture", "wait", &id]).await?;
    assert_eq!(run.code, 0, "{run:?}");
    let recovered = run.manifest()?;
    assert_eq!(recovered["requested"], manifest["requested"]);
    assert_eq!(std::fs::read(dir.join("default.png"))?, runtime::png());

    let run = fixture.boss(&["capture", "status", &id]).await?;
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(run.manifest()?["state"], "succeeded");
    assert_eq!(fixture.runtime.submission_count(), 1, "wait must not resubmit");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_cancels_the_job_and_reports_cleanup() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.runtime.set_mode(Mode::Running);
    let child = fixture.spawn(&["capture", "--commit", &fixture.base])?;
    fixture.runtime.wait_for_watch().await;
    child.interrupt()?;
    let run = child.finish().await?;
    assert_eq!(run.code, 130, "{run:?}");
    assert!(run.stderr.contains("cleanup complete"), "{run:?}");
    assert!(run.stderr.contains("building"), "{run:?}");
    assert_eq!(fixture.runtime.cancel_count(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_truncated_log_is_saved_and_marked_incomplete() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.runtime.set_mode(Mode::TruncatedLog);
    let run = fixture.boss(&["capture", "--commit", &fixture.base]).await?;
    assert_eq!(run.code, 0, "{run:?}");
    let manifest = run.manifest()?;
    let log = manifest_path(&manifest, "capture.log").expect("log in manifest");
    assert_eq!(std::fs::read(log)?, b"log\n");
    let complete = |name: &str| {
        manifest["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|artifact| artifact["name"] == name)
            .map(|artifact| artifact["complete"].clone())
    };
    assert_eq!(complete("capture.log"), Some(Value::Bool(false)));
    assert_eq!(complete("default.png"), Some(Value::Bool(true)));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_submission_is_recorded_as_the_engine_recorded_it() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.runtime.set_mode(Mode::Refused);
    let run = fixture.boss(&["capture", "--commit", &fixture.base]).await?;
    assert_eq!(run.code, 6, "{run:?}");
    assert_eq!(run.manifest()?["state"], "remote_unavailable");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wait_timeout_bounds_every_reply() -> Result<()> {
    let fixture = Fixture::new().await?;
    let submit = ["capture", "--commit", &fixture.base, "--wait-timeout", "1s"];
    for (mode, code, needle) in [
        (Mode::Queued, 6, "No local app was launched"),
        (Mode::SilentSubmit, 8, "did not answer"),
        (Mode::SilentWatch, 8, "stopped waiting while the job was building"),
    ] {
        fixture.runtime.set_mode(mode);
        let run = fixture.boss(&submit).await?;
        assert_eq!(run.code, code, "{mode:?}: {run:?}");
        assert!(run.stderr.contains(needle), "{mode:?}: {run:?}");
        let id = run.manifest()?["request_id"].as_str().unwrap().to_owned();
        assert!(
            run.stderr.contains(&format!("boss capture wait {id}")),
            "{mode:?}: {run:?}"
        );
    }
    assert_eq!(fixture.runtime.cancel_count(), 0);
    Ok(())
}
