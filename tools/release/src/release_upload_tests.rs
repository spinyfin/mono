use std::cell::{Cell, RefCell};
use std::time::Duration;

use super::*;
use crate::{CommandOutput, RunnerError};

struct InterruptedUpload {
    state: RefCell<Option<&'static str>>,
    leftover_state: &'static str,
    attempts: Cell<usize>,
    deleted: Cell<bool>,
    published: Cell<bool>,
    publish_after_failure: bool,
    requires_progress_only: bool,
}

impl CommandRunner for InterruptedUpload {
    fn upload_file(&self, request: &UploadRequest) -> Result<(), RunnerError> {
        assert!(self.state.borrow().is_none(), "a leftover asset would cause HTTP 422");
        assert_eq!(std::fs::read(&request.source).expect("body"), b"payload");
        self.attempts.set(self.attempts.get() + 1);
        if self.attempts.get() == 1
            || (self.requires_progress_only
                && !(request.config.overall_timeout.is_none()
                    && request.config.average_rate_grace.is_some()
                    && (1..UploadConfig::default().min_bytes_per_second)
                        .contains(&request.config.min_bytes_per_second)))
        {
            *self.state.borrow_mut() = Some(self.leftover_state);
            self.published.set(self.publish_after_failure);
            Err(RunnerError::new("interrupted connection"))
        } else {
            *self.state.borrow_mut() = Some("uploaded");
            Ok(())
        }
    }
}

impl release_process::CommandRunner for InterruptedUpload {
    fn run(&self, command: &Command) -> Result<CommandOutput, RunnerError> {
        let args: Vec<_> = command.args.iter().map(String::as_str).collect();
        let stdout = match args.as_slice() {
            ["auth", "token"] => "test-token".to_owned(),
            ["api", "repos/example/project/releases/7"] => {
                // GitHub's release response hides incomplete uploads.
                let assets: Vec<_> = self
                    .state
                    .borrow()
                    .filter(|state| *state == "uploaded")
                    .iter()
                    .map(|state| {
                        serde_json::json!({
                            "id": 9, "name": "asset", "size": 7, "state": state,
                            "digest": "sha256:239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e5",
                        })
                    })
                    .collect();
                serde_json::json!({"id":7, "tag_name":"demo-v1.0.0", "draft":!self.published.get(), "assets":assets})
                    .to_string()
            }
            [
                "api",
                "repos/example/project/releases/7/assets?per_page=100",
                "--paginate",
                "--slurp",
            ] => {
                let assets: Vec<_> = self
                    .state
                    .borrow()
                    .iter()
                    .map(|state| {
                        serde_json::json!({
                            "id": 9, "name": "asset", "size": 7, "state": state,
                        })
                    })
                    .collect();
                // A leftover on a later page must also be removed.
                serde_json::json!([[], assets]).to_string()
            }
            ["api", "-X", "DELETE", "repos/example/project/releases/assets/9"] => {
                assert!(!self.published.get(), "must not delete a published asset");
                assert!(self.state.borrow_mut().take().is_some());
                self.deleted.set(true);
                String::new()
            }
            _ => panic!("unexpected command: {command:?}"),
        };
        Ok(CommandOutput {
            success: true,
            stdout,
            stderr: String::new(),
        })
    }

    fn sleep(&self, _duration: Duration) {}
}

fn fixture(leftover_state: &'static str, publish_after_failure: bool) -> InterruptedUpload {
    InterruptedUpload {
        state: RefCell::new(None),
        leftover_state,
        attempts: Cell::new(0),
        deleted: Cell::new(false),
        published: Cell::new(false),
        publish_after_failure,
        requires_progress_only: false,
    }
}

fn upload(runner: &InterruptedUpload) -> Result<()> {
    let mut config = ReleaseConfig::parse(include_str!("testdata/alpha-release.toml"))?;
    config.repo = "example/project".to_owned();
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("asset");
    std::fs::write(&path, b"payload")?;
    upload_asset(runner, &config, "demo-v1.0.0", 7, "asset", &path)
}

#[test]
fn retry_removes_assets_hidden_from_the_release_response_before_resending() {
    for state in ["starter", "uploaded"] {
        let runner = fixture(state, false);
        upload(&runner).expect("fresh upload succeeds");
        assert!(runner.deleted.get());
        assert_eq!(runner.attempts.get(), 2);
        assert_eq!(*runner.state.borrow(), Some("uploaded"));
    }
}

#[test]
fn retry_does_not_delete_an_asset_if_the_release_was_published_meanwhile() {
    let runner = fixture("uploaded", true);
    let error = upload(&runner).expect_err("published during retry");
    assert!(format!("{error:#}").contains("already published"));
    assert!(!runner.deleted.get());
    assert_eq!(runner.attempts.get(), 1);
    assert_eq!(*runner.state.borrow(), Some("uploaded"));
}

#[test]
fn final_attempt_accepts_a_service_that_keeps_progressing_slowly() {
    let mut runner = fixture("starter", false);
    runner.requires_progress_only = true;
    upload(&runner).expect("slow final connection can finish");
    assert_eq!(runner.attempts.get(), 3);
    assert_eq!(*runner.state.borrow(), Some("uploaded"));
}
