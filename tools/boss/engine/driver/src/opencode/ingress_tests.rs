use super::*;
use crate::discovery::{CandidateRejection, PreparedSource, scan_once, validate_candidate_explained};
use std::{fs, os::unix::fs::symlink};

const RUN: &str = "fresh-opencode";

struct Fixture {
    driver: OpencodeBedrockDriver,
    state: OpencodeRuntimeState,
    _temp: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let workspace = root.join("workspace");
        let host = root.join("host");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&host).unwrap();
        let token = root.join("dummy-token");
        fs::write(&token, "DUMMY_TEST_TOKEN").unwrap();
        let mut driver = OpencodeBedrockDriver::with_provision_options(
            OpencodeProvisionOptions::builder()
                .homes_root(root.join("homes"))
                .transcripts_root(root.join("transcripts"))
                .host_home(host)
                .token_file(token)
                .build(),
        );
        driver.durable_progress_root = Some(true);
        let runtime = driver
            .provision_workspace(&workspace, "fixture brief", RUN)
            .await
            .unwrap()
            .unwrap();
        let state = OpencodeRuntimeState::from_driver_runtime_state(&runtime).unwrap();
        Self {
            driver,
            state,
            _temp: temp,
        }
    }

    fn ingress(&self) -> AgentJsonlFileIngress {
        let config = ProgressObservationConfig {
            run_id: RUN.into(),
            lease_id: "fixture".into(),
            workspace_path: self.state.workspace_path.clone(),
            events_socket_path: self._temp.path().join("events.sock"),
            forwarder_binary: self._temp.path().join("boss-event"),
        };
        let ProgressIngress::AgentJsonlFile(ingress) = self.driver.progress_observation_wiring(&config) else {
            panic!("OpenCode must report journal progress")
        };
        ingress
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        home::teardown_with(&self.state, self.driver.options.as_ref()).unwrap();
        home::reclaim_in(
            &self.driver.options.as_ref().unwrap().homes_root,
            &self.state.opencode_home,
        )
        .unwrap();
    }
}

#[tokio::test]
async fn real_provisioning_prepares_the_durable_root_and_rollback_reproduces_the_failure() {
    let mut fixture = Fixture::new().await;
    let alias = fixture.state.opencode_home.join("sessions");
    assert!(fs::symlink_metadata(&alias).unwrap().file_type().is_symlink());
    let ingress = fixture.ingress();
    assert_eq!(ingress.directory, fixture.state.journal_path.parent().unwrap());
    assert!(fs::symlink_metadata(&ingress.directory).unwrap().is_dir());
    assert_eq!(
        fs::canonicalize(&alias).unwrap(),
        fs::canonicalize(&ingress.directory).unwrap()
    );
    PreparedSource::new(ingress).unwrap();

    fixture.driver.durable_progress_root = Some(false);
    let error = PreparedSource::new(fixture.ingress()).unwrap_err();
    assert!(error.contains("sessions is not a real directory"), "{error}");
}

#[tokio::test]
async fn unsafe_durable_roots_still_fail_ingress_validation() {
    for kind in ["missing", "file", "symlink", "dangling-symlink"] {
        let fixture = Fixture::new().await;
        let ingress = fixture.ingress();
        fs::remove_dir(&ingress.directory).unwrap();
        match kind {
            "file" => fs::write(&ingress.directory, "not a directory").unwrap(),
            "symlink" => symlink(&fixture.state.workspace_path, &ingress.directory).unwrap(),
            "dangling-symlink" => symlink(fixture._temp.path().join("absent"), &ingress.directory).unwrap(),
            _ => {}
        }
        assert!(PreparedSource::new(ingress).is_err(), "accepted {kind}");
    }
}

#[tokio::test]
async fn replaced_roots_and_linked_journals_are_not_followed() {
    let fixture = Fixture::new().await;
    let ingress = fixture.ingress();
    let prepared = PreparedSource::new(ingress.clone())
        .unwrap()
        .with_binding(fixture.driver.progress_file_binding(RUN));
    let external = fixture._temp.path().join("outside.jsonl");
    fs::write(&external, "{}\n").unwrap();
    symlink(&external, &fixture.state.journal_path).unwrap();
    assert!(matches!(
        validate_candidate_explained(&prepared, &fixture.state.journal_path).unwrap(),
        Err(CandidateRejection::NotSingleLinkRegularFile)
    ));
    fs::remove_file(&fixture.state.journal_path).unwrap();
    fs::hard_link(&external, &fixture.state.journal_path).unwrap();
    assert!(matches!(
        validate_candidate_explained(&prepared, &fixture.state.journal_path).unwrap(),
        Err(CandidateRejection::NotSingleLinkRegularFile)
    ));
    fs::remove_file(&fixture.state.journal_path).unwrap();
    fs::rename(&ingress.directory, ingress.directory.with_extension("old")).unwrap();
    fs::create_dir(&ingress.directory).unwrap();
    assert!(
        scan_once(&prepared).is_err(),
        "a new inode must invalidate the prepared root"
    );
}

#[tokio::test]
async fn unsafe_run_ids_fail_before_provisioning() {
    let fixture = Fixture::new().await;
    for run in ["../escape", "/absolute", "nested/run"] {
        assert!(
            fixture
                .driver
                .provision_workspace(&fixture.state.workspace_path, "brief", run)
                .await
                .is_err()
        );
    }
}
