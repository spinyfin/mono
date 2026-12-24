//! A capture fleet whose next job ends the way a test asks.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use boss_engine::app::{CaptureRuntime, CaptureSubmitSpec, CaptureTransportError};
use boss_protocol::{CaptureArtifact, CaptureJobState, CaptureJobView};
use capture_protocol::plan::CapturePlan;
use capture_protocol::v1::source_entry::Change;
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Mode {
    #[default]
    Succeed,
    /// Stays in `building` until cancelled.
    Running,
    FailPreparing,
    FailBuilding,
    FailCapturing,
    MissingImage,
    Unclean,
    Busy,
    Unavailable,
    NotConfigured,
    OutcomeUnknown,
    /// Succeeds, but the fleet kept only the tail of its log.
    TruncatedLog,
    /// The submission itself is refused because no host is reachable.
    Refused,
    /// Accepted and never picked up by a host.
    Queued,
    /// The submission is never answered.
    SilentSubmit,
    /// The job builds, and watching it is never answered.
    SilentWatch,
}

/// What the engine handed to the fleet.
#[derive(Clone, Default)]
pub struct Submission {
    pub plan: String,
    /// `(path, description of the change)` for each uploaded entry.
    pub entries: Vec<(String, String)>,
}

#[derive(Default)]
struct State {
    mode: Mode,
    download_failures: usize,
    cancels: usize,
    submissions: Vec<Submission>,
    jobs: HashMap<String, (CaptureJobView, HashMap<String, Vec<u8>>)>,
}

#[derive(Default)]
pub struct ScriptedCapture {
    state: Mutex<State>,
    watched: Notify,
}

/// A well-formed 3x2 PNG header, which is all the CLI inspects.
pub fn png() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend_from_slice(&3_u32.to_be_bytes());
    bytes.extend_from_slice(&2_u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

fn artifact(name: &str, bytes: &[u8]) -> CaptureArtifact {
    let image = name.ends_with(".png");
    CaptureArtifact::builder()
        .complete(true)
        .name(name)
        .sha256(capture_protocol::sha256_hex(bytes))
        .size(bytes.len() as u64)
        .media_type(if image { "image/png" } else { "text/plain" })
        .maybe_width(image.then_some(3))
        .maybe_height(image.then_some(2))
        .build()
}

fn listed(mode: Mode, name: &str, bytes: &[u8]) -> CaptureArtifact {
    let mut listed = artifact(name, bytes);
    listed.complete = !(mode == Mode::TruncatedLog && name.ends_with(".log"));
    listed
}

fn uploaded(spec: &CaptureSubmitSpec) -> Vec<(String, String)> {
    let Some(frozen) = &spec.upload else {
        return Vec::new();
    };
    let upload = &frozen.upload;
    upload
        .manifest
        .entries
        .iter()
        .map(|entry| {
            let change = match entry.change.as_ref().expect("every entry has a change") {
                Change::Deleted(_) => "deleted".to_owned(),
                Change::SymlinkTarget(target) => format!("symlink {target}"),
                Change::File(file) => {
                    let content = std::fs::read_to_string(&upload.files[&entry.path]).expect("uploaded content");
                    let kind = if file.executable { "executable" } else { "file" };
                    format!("{kind} {content}")
                }
            };
            (entry.path.clone(), change)
        })
        .collect()
}

impl ScriptedCapture {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("scripted capture")
    }

    pub fn set_mode(&self, mode: Mode) {
        self.lock().mode = mode;
    }

    pub fn fail_downloads(&self, count: usize) {
        self.lock().download_failures = count;
    }

    pub fn last_submission(&self) -> Submission {
        self.lock().submissions.last().cloned().expect("a submission")
    }

    pub fn submission_count(&self) -> usize {
        self.lock().submissions.len()
    }

    pub fn cancel_count(&self) -> usize {
        self.lock().cancels
    }

    pub async fn wait_for_watch(&self) {
        tokio::time::timeout(Duration::from_secs(60), self.watched.notified())
            .await
            .expect("the CLI never watched the job");
    }

    fn job(&self, request_id: &str) -> Result<CaptureJobView, CaptureTransportError> {
        self.lock()
            .jobs
            .get(request_id)
            .map(|(job, _)| job.clone())
            .ok_or(CaptureTransportError::RemoteUnavailable)
    }
}

#[async_trait]
impl CaptureRuntime for ScriptedCapture {
    fn configured(&self) -> bool {
        true
    }

    fn set_admissions_enabled(&self, _enabled: bool) {}

    async fn submit(&self, spec: CaptureSubmitSpec) -> Result<CaptureJobView, CaptureTransportError> {
        let id = spec.request.request_uuid.clone();
        let plan = CapturePlan::decode(&spec.request.plan_json).expect("engine sends a valid plan");
        let entries = uploaded(&spec);
        let silent = self.lock().mode == Mode::SilentSubmit;
        if silent {
            std::future::pending::<()>().await;
        }
        let mut state = self.lock();
        state.submissions.push(Submission {
            plan: String::from_utf8_lossy(&spec.request.plan_json).into_owned(),
            entries,
        });
        let (job_state, phase) = match state.mode {
            Mode::Succeed | Mode::MissingImage | Mode::Unclean | Mode::TruncatedLog => {
                (CaptureJobState::Succeeded, None)
            }
            Mode::Running | Mode::SilentWatch => (CaptureJobState::Building, None),
            Mode::Queued => (CaptureJobState::Accepted, None),
            Mode::Refused => return Err(CaptureTransportError::RemoteUnavailable),
            Mode::SilentSubmit => unreachable!("never answered"),
            Mode::FailPreparing => (CaptureJobState::Failed, Some("preparing")),
            Mode::FailBuilding => (CaptureJobState::Failed, Some("building")),
            Mode::FailCapturing => (CaptureJobState::Failed, Some("capturing")),
            Mode::Unavailable => (CaptureJobState::RemoteUnavailable, None),
            Mode::Busy => return Err(CaptureTransportError::Busy),
            Mode::NotConfigured => return Err(CaptureTransportError::NotConfigured),
            Mode::OutcomeUnknown => return Err(CaptureTransportError::OutcomeUnknown { request_id: id }),
        };
        let mut files = HashMap::from([("capture.log".to_owned(), b"log\n".to_vec())]);
        if matches!(state.mode, Mode::Succeed | Mode::Unclean | Mode::TruncatedLog) {
            files.extend(plan.states.iter().map(|state| (state.output_png.clone(), png())));
        }
        let job = CaptureJobView::builder()
            .cleanup_verified(!matches!(
                state.mode,
                Mode::Unclean | Mode::Running | Mode::Queued | Mode::SilentWatch
            ))
            .cursor(1)
            .fallback_eligible(state.mode == Mode::Unavailable)
            .request_id(id.clone())
            .state(job_state)
            .maybe_phase(phase)
            .maybe_original_failure(phase.map(|phase| format!("{phase} broke")))
            .artifacts(
                files
                    .iter()
                    .map(|(name, bytes)| listed(state.mode, name, bytes))
                    .collect(),
            )
            .build();
        state.jobs.insert(id, (job.clone(), files));
        Ok(job)
    }

    async fn status(&self, request_id: &str) -> Result<CaptureJobView, CaptureTransportError> {
        self.job(request_id)
    }

    async fn cancel(&self, request_id: &str) -> Result<CaptureJobView, CaptureTransportError> {
        let mut state = self.lock();
        state.cancels += 1;
        let (job, _) = state
            .jobs
            .get_mut(request_id)
            .ok_or(CaptureTransportError::RemoteUnavailable)?;
        job.state = CaptureJobState::Cancelled;
        job.cleanup_verified = true;
        job.cursor += 1;
        Ok(job.clone())
    }

    async fn watch(
        &self,
        request_id: &str,
        cursor: u64,
        timeout: Duration,
    ) -> Result<CaptureJobView, CaptureTransportError> {
        self.watched.notify_one();
        let silent = self.lock().mode == Mode::SilentWatch;
        if silent {
            std::future::pending::<()>().await;
        }
        if self.job(request_id)?.cursor == cursor {
            tokio::time::sleep(timeout.min(Duration::from_millis(100))).await;
        }
        self.job(request_id)
    }

    async fn download(
        &self,
        request_id: &str,
        name: &str,
        dest: &Path,
    ) -> Result<CaptureArtifact, CaptureTransportError> {
        let mut state = self.lock();
        if state.download_failures > 0 {
            state.download_failures -= 1;
            std::fs::write(dest, b"partial").expect("partial download");
            return Err(CaptureTransportError::Invalid("interrupted transfer".into()));
        }
        let bytes = state
            .jobs
            .get(request_id)
            .and_then(|(_, files)| files.get(name))
            .ok_or(CaptureTransportError::RemoteUnavailable)?;
        std::fs::write(dest, bytes).expect("download");
        Ok(listed(state.mode, name, bytes))
    }
}
