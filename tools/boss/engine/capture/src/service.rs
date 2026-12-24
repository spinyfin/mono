use crate::{
    CaptureCaller, CaptureReply, CaptureRuntime, CaptureSubmitSpec, CaptureTransportError, RouterRuntime,
    download::Downloads,
    internal, invalid, job_event,
    ownership::{OwnedJob, OwnershipStore},
    refusal,
    source::{Uploads, build_upload, verify_workspace},
    transport_refusal,
    validation::{
        FALLBACK_FRESH_MS, MAX_WATCH_MS, RequestIdentity, ResolvedTimeouts, canonical_slug, confine_output_dir,
        effective_plan, unix_ms, uuid,
    },
    view_for,
};
use boss_protocol::{
    CAPTURE_LOCAL_FALLBACK_WARNING, CAPTURE_LOCAL_RUNNER_REQUIREMENT, CaptureJobState,
    CaptureLocalFallbackAuthorization, CaptureRefusal, CaptureRefusalCode, CaptureSourceKind, FrontendEvent,
    FrontendRequest,
};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::time::Duration;

struct ReservationGuard<'a> {
    ownership: &'a OwnershipStore,
    runtime: &'a dyn CaptureRuntime,
    id: &'a str,
    armed: bool,
}

impl<'a> ReservationGuard<'a> {
    fn new(ownership: &'a OwnershipStore, runtime: &'a dyn CaptureRuntime, id: &'a str) -> Self {
        Self {
            ownership,
            runtime,
            id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReservationGuard<'_> {
    fn drop(&mut self) {
        if self.armed && !self.runtime.request_journaled(self.id) {
            // The submit future was cancelled before the router journaled the
            // request, so no host can have accepted it. Do not leave a
            // reservation that would turn the next retry into outcome_unknown.
            if let Err(error) = self.ownership.remove(self.id) {
                tracing::warn!(request_id = self.id, %error, "failed to release cancelled capture reservation");
            }
        }
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into), builder_type(vis = "pub(crate)"), start_fn(vis = "pub(crate)"))]
pub struct CaptureService {
    runtime: Arc<dyn CaptureRuntime>,
    ownership: Option<OwnershipStore>,
    uploads: Mutex<Uploads>,
    downloads: Option<Downloads>,
    enabled: AtomicBool,
}

impl CaptureService {
    pub fn open(
        state_root: &Path,
        runtime: Option<Arc<dyn CaptureRuntime>>,
        enabled: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let directory = state_root.join("capture");
        std::fs::create_dir_all(&directory)?;
        let runtime = match runtime {
            Some(runtime) => runtime,
            None => RouterRuntime::from_installed(&directory, enabled)?
                .map(|r| r as Arc<dyn CaptureRuntime>)
                .unwrap_or_else(|| Arc::new(crate::runtime::NotConfiguredRuntime)),
        };
        runtime.set_admissions_enabled(enabled);
        Ok(Arc::new(Self {
            runtime,
            ownership: Some(OwnershipStore::open(&directory.join("ownership.sqlite"))?),
            uploads: Mutex::default(),
            downloads: Some(Downloads::open(&directory.join("downloads"))?),
            enabled: AtomicBool::new(enabled),
        }))
    }

    /// A service that reports capture as unavailable without touching any
    /// on-disk state. Used when startup storage or router construction fails
    /// so the engine itself can still boot.
    pub fn unavailable(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            runtime: Arc::new(crate::runtime::NotConfiguredRuntime),
            ownership: None,
            uploads: Mutex::default(),
            downloads: None,
            enabled: AtomicBool::new(enabled),
        })
    }

    pub fn set_admissions_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        self.runtime.set_admissions_enabled(enabled);
    }

    pub async fn handle(&self, caller: &CaptureCaller, req: FrontendRequest) -> FrontendEvent {
        self.handle_reply(caller, req).await.event
    }

    pub async fn handle_reply(&self, caller: &CaptureCaller, req: FrontendRequest) -> CaptureReply {
        match self.handle_result(caller, req).await {
            Ok((event, replayed)) => CaptureReply { event, replayed },
            Err(refusal) => CaptureReply {
                event: FrontendEvent::CaptureRefused { refusal },
                replayed: false,
            },
        }
    }

    /// Like [`Self::handle_reply`], but returns `None` if `cancel` resolves
    /// first. Dropping the handler future is safe: the submit path removes a
    /// reservation that the router never journaled, and a watch is read-only.
    pub async fn handle_reply_with_cancel(
        &self,
        caller: &CaptureCaller,
        req: FrontendRequest,
        cancel: impl std::future::Future<Output = ()>,
    ) -> Option<CaptureReply> {
        tokio::select! {
            reply = self.handle_reply(caller, req) => Some(reply),
            _ = cancel => None,
        }
    }

    fn ownership(&self) -> &OwnershipStore {
        self.ownership.as_ref().expect("capture state checked")
    }

    fn downloads(&self) -> &Downloads {
        self.downloads.as_ref().expect("capture state checked")
    }

    async fn handle_result(
        &self,
        caller: &CaptureCaller,
        req: FrontendRequest,
    ) -> Result<(FrontendEvent, bool), CaptureRefusal> {
        if self.ownership.is_none() || self.downloads.is_none() {
            return Err(if self.enabled.load(Ordering::Acquire) {
                refusal(
                    CaptureRefusalCode::NotConfigured,
                    "capture service state is unavailable",
                )
            } else {
                refusal(CaptureRefusalCode::Disabled, "remote capture is disabled")
            });
        }
        match req {
            req @ FrontendRequest::CaptureSubmit { .. } => self.submit(caller, req).await,
            req @ FrontendRequest::CaptureUploadSourceChunk { .. } => {
                if !self.enabled.load(Ordering::Acquire) {
                    return Err(refusal(CaptureRefusalCode::Disabled, "remote capture is disabled"));
                }
                let ack = self
                    .uploads
                    .lock()
                    .expect("capture uploads lock")
                    .chunk(&caller.execution_id, &req)?;
                Ok((FrontendEvent::CaptureSourceChunkAccepted { ack }, false))
            }
            FrontendRequest::DownloadCaptureResultChunk {
                request_id,
                artifact,
                offset,
                max_bytes,
                ..
            } => {
                let id = uuid(&request_id)?;
                self.owned(caller, &id)?;
                let chunk = self
                    .downloads()
                    .range(&*self.runtime, &id, &artifact, offset, max_bytes)
                    .await?;
                Ok((FrontendEvent::CaptureResultChunk { chunk }, false))
            }
            FrontendRequest::CaptureStatus { request_id, .. } => {
                let id = uuid(&request_id)?;
                let owned = self.owned(caller, &id)?;
                if owned.outcome == CaptureJobState::RemoteUnavailable {
                    return Ok((job_event(view_for(&id, owned.outcome, self.fresh(&owned))), false));
                }
                let job = self.runtime.status(&id).await.map_err(|e| transport_refusal(e, &id))?;
                self.ownership().update(&id, job.state, false).map_err(internal)?;
                Ok((job_event(job), false))
            }
            FrontendRequest::CaptureWatch {
                request_id,
                cursor,
                timeout_ms,
                ..
            } => {
                let id = uuid(&request_id)?;
                self.owned(caller, &id)?;
                let job = self
                    .runtime
                    .watch(&id, cursor, Duration::from_millis(timeout_ms.clamp(1, MAX_WATCH_MS)))
                    .await
                    .map_err(|e| transport_refusal(e, &id))?;
                self.ownership().update(&id, job.state, false).map_err(internal)?;
                Ok((job_event(job), false))
            }
            FrontendRequest::CancelCapture { request_id, .. } => {
                let id = uuid(&request_id)?;
                self.owned(caller, &id)?;
                let job = self.runtime.cancel(&id).await.map_err(|e| transport_refusal(e, &id))?;
                self.ownership().update(&id, job.state, false).map_err(internal)?;
                Ok((job_event(job), false))
            }
            _ => Err(invalid("not a capture request")),
        }
    }

    fn owned(&self, caller: &CaptureCaller, id: &str) -> Result<OwnedJob, CaptureRefusal> {
        let owned = self.ownership().get(id).map_err(internal)?.ok_or_else(|| {
            refusal(
                CaptureRefusalCode::Unauthorized,
                "this execution does not own that capture request",
            )
        })?;
        if owned.execution_id != caller.execution_id
            || owned.work_item_id != caller.work_item_id
            || owned.workspace != caller.workspace.to_string_lossy()
        {
            return Err(refusal(
                CaptureRefusalCode::Unauthorized,
                "this execution does not own that capture request",
            ));
        }
        Ok(owned)
    }

    fn fresh(&self, owned: &OwnedJob) -> bool {
        let now = unix_ms();
        owned.fallback_eligible && owned.recorded_at_ms <= now && now - owned.recorded_at_ms <= FALLBACK_FRESH_MS
    }

    async fn replay(
        &self,
        caller: &CaptureCaller,
        id: &str,
        identity: &RequestIdentity,
    ) -> Result<FrontendEvent, CaptureRefusal> {
        let owned = self.owned(caller, id)?;
        tracing::debug!(
            request_id = owned.request_id,
            absolute_deadline = owned.absolute_unix_ms,
            "replaying capture request"
        );
        if owned.identity.as_ref() != Some(identity) {
            return Err(invalid("request UUID was already used for different content"));
        }
        // Status and cancellation are allowed with admissions disabled. Never
        // issue a new submission while the first caller may still be sending.
        if owned.outcome == CaptureJobState::RemoteUnavailable {
            return Ok(job_event(view_for(id, owned.outcome, self.fresh(&owned))));
        }
        match self.runtime.status(id).await {
            Ok(job) => {
                self.ownership().update(id, job.state, false).map_err(internal)?;
                Ok(job_event(job))
            }
            Err(_) => Ok(job_event(view_for(id, owned.outcome, false))),
        }
    }

    async fn submit(
        &self,
        caller: &CaptureCaller,
        req: FrontendRequest,
    ) -> Result<(FrontendEvent, bool), CaptureRefusal> {
        let FrontendRequest::CaptureSubmit {
            request_id,
            repository,
            commit_sha,
            source,
            plan_json,
            selected_states,
            required_render_profile,
            wait_timeout_ms,
            build_timeout_ms,
            capture_timeout_ms,
            output_dir,
            local_after_unavailable,
            tree_digest,
            upload_id,
            ..
        } = req
        else {
            unreachable!()
        };
        let id = uuid(&request_id)?;
        if commit_sha.len() != 40 || !commit_sha.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(invalid("commit_sha must be a full hex SHA"));
        }
        let repository = canonical_slug(&repository)
            .filter(|r| canonical_slug(&caller.product_slug).as_ref() == Some(r))
            .ok_or_else(|| {
                refusal(
                    CaptureRefusalCode::Confinement,
                    "repository is not the authenticated workspace's product remote",
                )
            })?;
        match source {
            CaptureSourceKind::Remote if tree_digest.is_some() || upload_id.is_some() => {
                return Err(invalid("remote source cannot include an overlay"));
            }
            CaptureSourceKind::Workspace
                if tree_digest
                    .as_ref()
                    .is_none_or(|d| d.len() != 64 || !d.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) =>
            {
                return Err(invalid("workspace source requires a content digest"));
            }
            _ => {}
        }
        let profile = required_render_profile.unwrap_or_default();
        if profile.len() > 128 || profile.contains(['\0', '\n', '\r']) {
            return Err(invalid("invalid render profile"));
        }
        let identity = RequestIdentity::builder()
            .repository(repository)
            .commit_sha(commit_sha.to_ascii_lowercase())
            .source(source)
            .maybe_tree_digest(tree_digest)
            .plan_json(effective_plan(&plan_json, &selected_states)?)
            .required_render_profile(profile)
            .timeouts(ResolvedTimeouts::resolve(
                wait_timeout_ms,
                build_timeout_ms,
                capture_timeout_ms,
            )?)
            .output_dir(confine_output_dir(&caller.workspace, &output_dir)?)
            .build();
        if let Some(prior_id) = local_after_unavailable {
            if !self.enabled.load(Ordering::Acquire) {
                return Err(refusal(CaptureRefusalCode::Disabled, "remote capture is disabled"));
            }
            let prior_id = uuid(&prior_id)?;
            let prior = match self.ownership().get(&prior_id).map_err(internal)? {
                Some(_) => self.owned(caller, &prior_id)?,
                None => {
                    return Err(refusal(
                        CaptureRefusalCode::NotEligible,
                        "local fallback requires a current matching remote-unavailable result",
                    ));
                }
            };
            if prior.identity.as_ref() != Some(&identity)
                || prior.outcome != CaptureJobState::RemoteUnavailable
                || !self.fresh(&prior)
            {
                return Err(refusal(
                    CaptureRefusalCode::NotEligible,
                    "local fallback requires a current matching remote-unavailable result",
                ));
            }
            return Ok((
                FrontendEvent::CaptureLocalFallbackAuthorized {
                    authorization: CaptureLocalFallbackAuthorization::builder()
                        .after_unavailable(prior_id)
                        .request_id(id)
                        .runner_requirement(CAPTURE_LOCAL_RUNNER_REQUIREMENT)
                        .warning(CAPTURE_LOCAL_FALLBACK_WARNING)
                        .build(),
                },
                false,
            ));
        }
        if self.ownership().get(&id).map_err(internal)?.is_some() {
            return self.replay(caller, &id, &identity).await.map(|event| (event, true));
        }
        if !self.enabled.load(Ordering::Acquire) {
            return Err(refusal(CaptureRefusalCode::Disabled, "remote capture is disabled"));
        }
        if !self.runtime.configured() {
            return Err(transport_refusal(CaptureTransportError::NotConfigured, &id));
        }
        let workspace_upload_id = if source == CaptureSourceKind::Workspace {
            Some(upload_id.ok_or_else(|| invalid("workspace source requires a completed overlay upload"))?)
        } else {
            None
        };
        let deadlines = identity.timeouts.deadlines(unix_ms());
        if !self
            .ownership()
            .reserve(&id, caller, &identity, deadlines.absolute_unix_ms)
            .map_err(internal)?
        {
            // The winning submit owns the upload; a losing replay must not
            // consume it.
            return self.replay(caller, &id, &identity).await.map(|event| (event, true));
        }
        let mut reservation = ReservationGuard::new(self.ownership(), self.runtime.as_ref(), &id);
        let upload = if let Some(upload_id) = workspace_upload_id.as_deref() {
            let overlay =
                self.uploads
                    .lock()
                    .expect("capture uploads lock")
                    .peek(&caller.execution_id, &id, upload_id)?;
            let identity = identity.clone();
            let workspace = caller.workspace.clone();
            Some(
                tokio::task::spawn_blocking(move || {
                    let frozen = build_upload(&identity, overlay)?;
                    verify_workspace(&workspace, &frozen.upload).map_err(|error| {
                        tracing::warn!(error = %error, "capture workspace verification failed");
                        refusal(
                            CaptureRefusalCode::Confinement,
                            "overlay differs from the authenticated workspace snapshot",
                        )
                    })?;
                    Ok::<_, CaptureRefusal>(frozen)
                })
                .await
                .map_err(internal)??,
            )
        } else {
            None
        };
        let request = capture_protocol::v1::SubmitJobRequest {
            request_uuid: id.clone(),
            canonical_request_hash: String::new(),
            source: Some(capture_protocol::v1::PinnedSource {
                repository: identity.repository.clone(),
                commit_sha: identity.commit_sha.clone(),
                upload_handle: String::new(),
                tree_digest: identity.tree_digest.clone().unwrap_or_default(),
            }),
            plan_json: identity.plan_json.clone(),
            deadlines: Some(deadlines),
            required_render_profile: identity.required_render_profile.clone(),
        };
        let spec = CaptureSubmitSpec::builder()
            .request(request)
            .wait_timeout(Duration::from_millis(identity.timeouts.wait_ms))
            .maybe_upload(upload)
            .build();
        match self.runtime.submit(spec).await {
            Ok(job) => {
                // The router accepted the request, so the caller no longer
                // needs the staged workspace overlay.
                reservation.disarm();
                if let Some(upload_id) = workspace_upload_id.as_deref() {
                    self.uploads
                        .lock()
                        .expect("capture uploads lock")
                        .consume(&caller.execution_id, &id, upload_id);
                }
                let unavailable = job.state == CaptureJobState::RemoteUnavailable && job.fallback_eligible;
                self.ownership().update(&id, job.state, unavailable).map_err(internal)?;
                if unavailable {
                    return Err(transport_refusal(CaptureTransportError::RemoteUnavailable, &id));
                }
                Ok((job_event(job), false))
            }
            Err(error) => {
                match &error {
                    CaptureTransportError::RemoteUnavailable => self
                        .ownership()
                        .update(&id, CaptureJobState::RemoteUnavailable, true)
                        .map_err(internal)?,
                    CaptureTransportError::Busy
                    | CaptureTransportError::Disabled
                    | CaptureTransportError::Incompatible
                    | CaptureTransportError::NotConfigured
                    | CaptureTransportError::NotSubmitted
                    | CaptureTransportError::Unauthorized
                    | CaptureTransportError::Unavailable => self.ownership().remove(&id).map_err(internal)?,
                    // Post-journal failures retain ownership and the stable
                    // request identity, even if the worker lost its reply.
                    CaptureTransportError::Invalid(_) | CaptureTransportError::OutcomeUnknown { .. } => {}
                }
                // Keep the staged upload for a retry when the router did not
                // accept the request.
                reservation.disarm();
                Err(transport_refusal(error, &id))
            }
        }
    }
}
