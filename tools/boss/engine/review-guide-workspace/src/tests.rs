use super::*;
use boss_engine_test_git::jj::JjRepo;

fn validate_required(
    workspace: &std::path::Path,
    packet: &boss_pr_review_sources::SourcePacket,
    raw: &str,
) -> anyhow::Result<boss_review_guide::ValidatedGuide> {
    validate(workspace, packet, raw, boss_review_guide::ConciseCheckPolicy::Required)
}

#[test]
fn checkout_and_links_use_comparison_commits_despite_branch_and_working_file_changes() {
    let dir = tempfile::tempdir().unwrap();
    let repo = JjRepo::new(dir.path());
    let base = JjRepo::run(&repo.repo, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
    JjRepo::run(&repo.repo, &["new", &base]);
    std::fs::write(repo.repo.join("caller.rs"), "fn caller() {\n    fixed();\n}\n").unwrap();
    JjRepo::run(&repo.repo, &["describe", "-m", "Add caller"]);
    let head = JjRepo::run(&repo.repo, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
    let mut packet = source_packet(&base, &head);
    packet.merge_base_sha = base.clone();
    packet.files.clear();
    JjRepo::run(&repo.worker, &["new", &head]);
    assert!(verify(&repo.worker, &packet).is_ok());
    assert_eq!(
        git(&repo.worker, &["cat-file", "blob", &format!("{base}:base.txt")]).unwrap(),
        b"baseline\n"
    );
    JjRepo::run(&repo.repo, &["new", &head]);
    std::fs::write(repo.repo.join("caller.rs"), "unrelated new main\n").unwrap();
    JjRepo::run(&repo.repo, &["bookmark", "set", "main", "-r", "@"]);
    assert!(
        verify(&repo.worker, &packet).is_ok(),
        "moving main cannot change the guide checkout"
    );
    let guide = |sha: &str, path: &str, range: &str| {
        format!(
            "# Guide\n## Orientation\nA change.\n## Problem\n## Fix\n## Walkthrough\n[code](https://github.com/{}/blob/{sha}/{path}#{range})\n## Tests\n## Evidence\nNo validation results reported; no screenshots registered.",
            packet.head_repository
        )
    };
    assert!(validate_required(&repo.worker, &packet, &guide(&head, "caller.rs", "L1-L3")).is_ok());
    let whole_file = guide(&head, "caller.rs", "L1").replace("#L1", "");
    assert!(validate_required(&repo.worker, &packet, &whole_file).is_ok());
    assert!(validate_required(&repo.worker, &packet, &whole_file.replace("caller.rs", "missing.rs")).is_err());
    assert!(validate_required(&repo.worker, &packet, &guide(&base, "base.txt", "L1")).is_ok());
    for (sha, path, lines) in [
        (&head, "caller.rs", "L4"),
        (&base, "caller.rs", "L1"),
        (&head, "missing.rs", "L1"),
        (&head, "caller.rs", "L0"),
        (&head, "caller.rs", "L3-L1"),
    ] {
        assert!(validate_required(&repo.worker, &packet, &guide(sha, path, lines)).is_err());
    }
    for link in [
        format!(
            "<https://github.com/{}/blob/{head}/missing.rs#L1>",
            packet.head_repository
        ),
        format!(
            "[ref]: https://github.com/{}/blob/{head}/missing.rs#L1",
            packet.head_repository
        ),
    ] {
        assert!(
            validate_required(
                &repo.worker,
                &packet,
                &format!("{}\n{link}", guide(&head, "caller.rs", "L1"))
            )
            .is_err()
        );
    }
    std::fs::write(repo.worker.join("caller.rs"), "tampered\n").unwrap();
    assert!(
        verify(&repo.worker, &packet).is_err(),
        "dirty checkout must fail pin verification"
    );
    assert!(
        validate_required(&repo.worker, &packet, &guide(&head, "caller.rs", "L3")).is_ok(),
        "link validation reads git objects, not working files"
    );
    packet.head_sha = base;
    assert!(verify(&repo.worker, &packet).is_err(), "mismatched SHA must fail");
}

fn source_packet(base: &str, head: &str) -> SourcePacket {
    SourcePacket::builder()
        .schema_version(2)
        .canonical_pr_url("https://github.com/acme/widget/pull/9")
        .pr_number(9)
        .title("Fix retry")
        .base_repository("acme/widget")
        .head_repository("acme/widget")
        .observed_base_sha(base)
        .merge_base_sha(base)
        .head_sha(head)
        .files(Vec::new())
        .omissions(Vec::new())
        .build()
}

#[test]
fn previous_head_requires_a_full_sha_of_a_local_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = JjRepo::new(dir.path());
    let head = JjRepo::run(&repo.repo, &["log", "--no-graph", "-r", "@", "-T", "commit_id"]);
    verify_previous_head(&repo.worker, &head).unwrap();
    for invalid in ["main", "--help", &head[..12], &"z".repeat(40)] {
        assert!(
            verify_previous_head(&repo.worker, invalid)
                .unwrap_err()
                .to_string()
                .contains("full immutable SHAs")
        );
    }
    assert!(verify_previous_head(&repo.worker, &"0".repeat(40)).is_err());
    let blob = String::from_utf8(git(&repo.worker, &["rev-parse", &format!("{head}:base.txt")]).unwrap()).unwrap();
    assert!(
        verify_previous_head(&repo.worker, blob.trim())
            .unwrap_err()
            .to_string()
            .contains("not a local commit")
    );
}

#[test]
fn work_runs_without_a_runtime() {
    assert_eq!(off_runtime_worker(|| 42), 42);
}

#[tokio::test]
async fn work_runs_on_a_current_thread_runtime() {
    assert_eq!(off_runtime_worker(|| 42), 42);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn blocking_work_releases_the_runtime_worker() {
    let (send, receive) = std::sync::mpsc::channel();
    let (started, ready) = tokio::sync::oneshot::channel();
    let blocked = tokio::spawn(async move {
        off_runtime_worker(|| {
            started.send(()).unwrap();
            receive.recv_timeout(std::time::Duration::from_secs(10)).unwrap()
        })
    });
    ready.await.unwrap();
    tokio::spawn(async move { send.send(()).unwrap() }).await.unwrap();
    blocked.await.unwrap();
}
