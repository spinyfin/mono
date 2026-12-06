use super::*;
use std::fs;
use std::os::unix::fs::symlink;

#[test]
fn rejects_repo_state_before_creating_it_including_linked_and_parent_paths() {
    let tmp = tempfile::tempdir().unwrap();
    for marker in [".git", ".jj", "MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"] {
        let repo = tmp.path().join(marker.replace('.', "-"));
        fs::create_dir(&repo).unwrap();
        fs::write(repo.join(marker), "").unwrap();
        let home = repo.join(".boss/qualification/homes/run/process-home");
        let error = outside_checkout(&home).unwrap_err();
        assert!(format!("{error:#}").contains("inside repository checkout"), "{error}");
        assert!(!repo.join(".boss").exists());
        let link = tmp.path().join(format!("link-{}", marker.replace('.', "-")));
        symlink(&repo, &link).unwrap();
        assert!(outside_checkout(&link.join("missing/cache")).is_err());
        fs::create_dir(repo.join("child")).unwrap();
        assert!(outside_checkout(&link.join("child/../cache")).is_err());
        assert!(outside_checkout(&tmp.path().join("unrelated-cache")).is_ok());
    }
}

#[test]
fn markerless_scratch_workspace_cannot_contain_its_process_home() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("scratch");
    fs::create_dir(&workspace).unwrap();
    assert!(outside_workspace(&workspace.join("process-home"), &workspace).is_err());
    assert!(outside_workspace(&tmp.path().join("scratch-sibling/home"), &workspace).is_ok());
}

#[test]
fn worker_provisioners_reject_checkout_home_overrides_before_writing() {
    use crate::agy::test_environment::EnvGuard;
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(repo.join(".jj")).unwrap();
    let homes = repo.join(".boss/homes");
    let _env = EnvGuard::set(&[
        (crate::agy::AGY_HOMES_ROOT_ENV, homes.to_str().unwrap()),
        (crate::grok::GROK_HOMES_ROOT_ENV, homes.to_str().unwrap()),
        (crate::kiro::KIRO_HOMES_ROOT_ENV, homes.to_str().unwrap()),
        (crate::codex::CODEX_HOMES_ROOT_ENV, homes.to_str().unwrap()),
    ]);
    use crate::AgentDriver;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let kind = crate::ExecutionWorkspaceKind::Cube;
    let results = [
        executor
            .block_on(crate::agy::AgyDriver::default().provision_workspace(&repo, "", "run"))
            .map(|_| ()),
        executor
            .block_on(crate::grok::GrokDriver::default().provision_workspace(&repo, "", "run"))
            .map(|_| ()),
        executor
            .block_on(crate::codex::CodexDriver::default().provision_workspace(&repo, "", "run"))
            .map(|_| ()),
        crate::kiro::provision_kiro_home_with_kind(&repo, "", "run", kind, false).map(|_| ()),
    ];
    for result in results {
        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains("inside repository checkout"), "{error:#}");
    }
    assert!(!repo.join(".boss").exists());
}

#[test]
fn home_dotfiles_repo_is_ignored_below_home_but_rejected_for_evidence_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let host_home = tmp.path().join("host-home");
    fs::create_dir(&host_home).unwrap();
    fs::create_dir(host_home.join(".git")).unwrap();
    let _home = crate::test_support::home_override(&host_home);

    let cache = host_home.join(".cache/bazel");
    assert!(outside_checkout_below_home(&cache).is_ok());
    assert!(outside_checkout(&host_home.join(".boss/qualification")).is_err());

    let nested = host_home.join("repo");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("MODULE.bazel"), "").unwrap();
    let error = outside_checkout_below_home(&nested.join(".boss/cache")).unwrap_err();
    assert!(format!("{error:#}").contains("inside repository checkout"), "{error:#}");
}
