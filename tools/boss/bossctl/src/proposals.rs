//! `bossctl work proposals list` / `bossctl work proposals show` — the
//! coordinator-facing read surface for the `worker_proposals` ledger.
//!
//! Uses `RunsService` over the engine's client API; falls back to direct
//! `state.db` reads only when `client_operator_api` is reported disabled.
//! Per the proposal-API design's §"UI visibility and provenance", proposals get
//! no app-side listing surface; this is the full ledger, including
//! `rejected`/`expired`/`superseded` history.

use std::path::PathBuf;

use anyhow::{Context, Result};
use boss_protocol::{ProjectPlanRecord, ProposalKind, ProposalState, WorkerProposal};
use boss_protocol_client_convert::{
    project_plan_record_from_proto, proposal_kind_to_proto, proposal_state_to_proto, worker_proposal_from_proto,
};
use boss_protocol_client_operator::v1::{GetProjectPlanRequest, GetWorkerProposalRequest, ListWorkerProposalsRequest};
use tonic::Code;

use crate::api_client::{ApiCallOutcome, ApiClient, PermissionHint, request};
use crate::open_state_db_read_only;

const GET_PROJECT_PLAN_PATH: &str = "/boss.client.v1.WorkCatalogService/GetProjectPlan";
const LIST_WORKER_PROPOSALS_PATH: &str = "/boss.client.v1.RunsService/ListWorkerProposals";
const GET_WORKER_PROPOSAL_PATH: &str = "/boss.client.v1.RunsService/GetWorkerProposal";

/// `bossctl work proposals list` — optionally filtered by
/// execution/work-item/kind/state, newest first, bounded by `limit` (`0` =
/// unlimited, matching the `--tail` convention elsewhere in this CLI).
///
/// `state` is left unfiltered by default rather than defaulting to
/// `proposed` only — the `rejected`/`expired` history is the point of this
/// verb.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn work_proposals_list(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    execution_id: Option<String>,
    work_item_id: Option<String>,
    kind: Option<String>,
    state: Option<String>,
    limit: usize,
) -> Result<()> {
    let kind = kind
        .map(|k| k.parse::<ProposalKind>())
        .transpose()
        .map_err(|err| anyhow::anyhow!(err))
        .context("parsing --kind")?;
    let state = state
        .map(|s| s.parse::<ProposalState>())
        .transpose()
        .map_err(|err| anyhow::anyhow!(err))
        .context("parsing --state")?;
    let limit = if limit == 0 { None } else { Some(limit) };

    let api =
        ApiClient::connect_for_state(socket_path, state_root.as_deref(), PermissionHint::CoordinatorAllowed).await?;
    let client = api.runs_client();
    let mut offset = 0u64;
    let mut fetched_any = false;
    let mut proposals: Vec<WorkerProposal> = Vec::new();
    loop {
        let outcome = api
            .call_domain_outcome(LIST_WORKER_PROPOSALS_PATH, || {
                let mut client = client.clone();
                let body = ListWorkerProposalsRequest {
                    execution_id: execution_id.clone(),
                    work_item_id: work_item_id.clone(),
                    kind: kind.map_or(0, |k| proposal_kind_to_proto(k) as i32),
                    state: state.map_or(0, |s| proposal_state_to_proto(s) as i32),
                    limit: limit.map(|n| n as u64),
                    offset,
                };
                async move { client.list_worker_proposals(request(body)).await }
            })
            .await?;
        match outcome {
            ApiCallOutcome::Ok(response) => {
                fetched_any = true;
                let response = response.into_inner();
                let next_offset = response.next_offset;
                let page: Vec<WorkerProposal> = response
                    .proposals
                    .into_iter()
                    .map(worker_proposal_from_proto)
                    .collect::<std::result::Result<_, _>>()
                    .context("decoding worker proposals")?;
                proposals.extend(page);
                match next_offset {
                    Some(next) if next > offset => offset = next,
                    Some(_) => {
                        anyhow::bail!("server returned non-advancing pagination offset for ListWorkerProposals")
                    }
                    None => {
                        render_proposals_list(json, limit, &proposals);
                        return Ok(());
                    }
                }
            }
            ApiCallOutcome::DisabledByFlag { flag, message } => {
                if fetched_any {
                    anyhow::bail!(
                        "engine disabled `{LIST_WORKER_PROPOSALS_PATH}` mid-read: {message}; run `bossctl flags set {flag} on`"
                    );
                }
                return work_proposals_list_from_db(json, state_root, execution_id, work_item_id, kind, state, limit);
            }
        }
    }
}

/// Direct `state.db` read of `work proposals list`, kept only while the
/// `client_operator_api` kill switch is off.
fn work_proposals_list_from_db(
    json: bool,
    state_root: Option<PathBuf>,
    execution_id: Option<String>,
    work_item_id: Option<String>,
    kind: Option<ProposalKind>,
    state: Option<ProposalState>,
    limit: Option<usize>,
) -> Result<()> {
    let db = open_state_db_read_only(state_root)?;
    // Shared choke point: short ids resolve (or hard-error) before the
    // proposals filter so a bare T-form never silently matches nothing.
    let work_item_id = work_item_id
        .map(|id| db.resolve_work_item_ref_strict(&id))
        .transpose()
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let proposals = db
        .list_worker_proposals(execution_id.as_deref(), work_item_id.as_deref(), kind, state, limit)
        .context("listing worker proposals")?;
    render_proposals_list(json, limit, &proposals);
    Ok(())
}

fn render_proposals_list(json: bool, limit: Option<usize>, proposals: &[WorkerProposal]) {
    if let Some(note) = truncation_note(limit, proposals.len()) {
        eprintln!("{note}");
    }

    if json {
        println!(
            "{}",
            serde_json::json!({
                "proposals": proposals,
            })
        );
    } else if proposals.is_empty() {
        println!("no proposals match the given filters");
    } else {
        for proposal in proposals {
            print_proposal_row(proposal);
        }
    }
}

fn truncation_note(limit: Option<usize>, proposal_count: usize) -> Option<String> {
    limit
        .filter(|&n| proposal_count == n)
        .map(|n| format!("note: showing the newest {n} proposals; pass --limit 0 for the full ledger"))
}

/// `bossctl work proposals show <prp_id>` — the full stored record for one
/// proposal, including its payload and disposition. Uses
/// `RunsService.GetWorkerProposal`; falls back to direct `state.db` only when
/// `client_operator_api` is reported disabled.
pub(crate) async fn work_proposals_show(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    id: &str,
) -> Result<()> {
    let api =
        ApiClient::connect_for_state(socket_path, state_root.as_deref(), PermissionHint::CoordinatorAllowed).await?;
    let client = api.runs_client();
    let outcome = api
        .call_domain_outcome(GET_WORKER_PROPOSAL_PATH, || {
            let mut client = client.clone();
            let body = GetWorkerProposalRequest {
                proposal_id: id.to_owned(),
            };
            async move { client.get_worker_proposal(request(body)).await }
        })
        .await
        .context("reading worker proposal")?;
    match outcome {
        ApiCallOutcome::Ok(response) => {
            let proposal = response
                .into_inner()
                .proposal
                .ok_or_else(|| anyhow::anyhow!("missing proposal in GetWorkerProposal response"))?;
            let proposal = worker_proposal_from_proto(proposal).context("decoding worker proposal")?;
            render_proposal_show(json, &proposal);
            Ok(())
        }
        ApiCallOutcome::DisabledByFlag { .. } => work_proposals_show_from_db(json, state_root, id),
    }
}

/// Direct `state.db` read of `work proposals show`, kept only while the
/// `client_operator_api` kill switch is off.
fn work_proposals_show_from_db(json: bool, state_root: Option<PathBuf>, id: &str) -> Result<()> {
    let db = open_state_db_read_only(state_root)?;
    let proposal = db.get_worker_proposal(id).context("reading worker proposal")?;
    render_proposal_show(json, &proposal);
    Ok(())
}

fn render_proposal_show(json: bool, proposal: &WorkerProposal) {
    if json {
        println!("{}", serde_json::json!({ "proposal": proposal }));
    } else {
        print_proposal_detail(proposal);
    }
}

/// `bossctl work project-plan <design-task>` — the latest validated plan
/// stored against a design task. Uses `WorkCatalogService.GetProjectPlan` over
/// the engine's client API; reads `state.db` directly **only** when the engine
/// reports `client_operator_api` disabled.
pub(crate) async fn work_project_plan(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    design_task_id: &str,
) -> Result<()> {
    let api =
        ApiClient::connect_for_state(socket_path, state_root.as_deref(), PermissionHint::CoordinatorAllowed).await?;
    let client = api.work_catalog_client();
    let outcome = api
        .call_outcome_with_status(GET_PROJECT_PLAN_PATH, || {
            let mut client = client.clone();
            let body = GetProjectPlanRequest {
                design_task_id: design_task_id.to_owned(),
            };
            async move { client.get_project_plan(request(body)).await }
        })
        .await
        .map_err(|status| {
            if matches!(status.code(), Code::NotFound | Code::InvalidArgument) {
                anyhow::anyhow!(status.message().to_owned())
            } else {
                api.explain_call_status(GET_PROJECT_PLAN_PATH, *status)
            }
        })?;
    match outcome {
        ApiCallOutcome::Ok(response) => {
            let response = response.into_inner();
            let plan = response
                .project_plan
                .map(project_plan_record_from_proto)
                .transpose()
                .context("decoding stored project plan")?;
            render_project_plan(json, &response.design_task_id, plan.as_ref());
            Ok(())
        }
        ApiCallOutcome::DisabledByFlag { .. } => work_project_plan_from_db(json, state_root, design_task_id),
    }
}

/// Direct `state.db` read of `work project-plan`, used only while the
/// `client_operator_api` kill switch is off.
fn work_project_plan_from_db(json: bool, state_root: Option<PathBuf>, design_task_id: &str) -> Result<()> {
    if design_task_id.trim().is_empty() || design_task_id.chars().any(char::is_control) {
        anyhow::bail!("invalid design_task_id");
    }
    let db = open_state_db_read_only(state_root)?;
    let design_task_id = db
        .resolve_work_item_ref_strict(design_task_id)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let plan = db
        .project_plan_for_design_task(&design_task_id)
        .context("reading stored project plan")?;
    render_project_plan(json, &design_task_id, plan.as_ref());
    Ok(())
}

fn render_project_plan(json: bool, design_task_id: &str, plan: Option<&ProjectPlanRecord>) {
    if json {
        println!("{}", serde_json::json!({ "project_plan": plan }));
    } else if let Some(plan) = plan {
        println!(
            "design_task: {}  pr_head: {}  submitted_by: {}  updated_at: {}",
            plan.design_task_id,
            plan.pr_head_sha.as_deref().unwrap_or("(not yet bound)"),
            plan.submitted_execution_id,
            plan.updated_at
        );
        println!(
            "editorial_review: status={}  round={}  verdict={}  reviewed_by={}  event={}",
            plan.review.status,
            plan.review.round,
            plan.review
                .verdict
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".to_owned()),
            plan.review.reviewed_by.as_deref().unwrap_or("-"),
            plan.review.review_event_id.as_deref().unwrap_or("-"),
        );
        if let Some(summary) = &plan.review.summary {
            println!("review_summary: {summary}");
        }
        if let Some(question_id) = &plan.review.escalation_question_id {
            println!("escalation_question: {question_id}");
        }
        if !plan.review.findings.is_empty() {
            println!("findings:");
            for finding in &plan.review.findings {
                println!("  - {finding}");
            }
        }
        println!("{}", plan.plan.render_markdown());
    } else {
        println!("no validated project plan stored for {design_task_id}");
    }
}

fn print_proposal_row(proposal: &WorkerProposal) {
    let work_item = proposal.work_item_id.as_deref().unwrap_or("-");
    println!(
        "{}  [{}]  kind={}  execution={}  work_item={}  created={}",
        proposal.id, proposal.state, proposal.kind, proposal.execution_id, work_item, proposal.created_at,
    );
    if let Some(applied_ref) = &proposal.applied_ref {
        println!("  applied_ref: {applied_ref}");
    }
    if let Some(decision_reason) = &proposal.decision_reason {
        let decided_by = proposal
            .decided_by
            .map(|d| d.to_string())
            .unwrap_or_else(|| "-".to_owned());
        println!("  decision ({decided_by}): {decision_reason}");
    }
}

/// Human-readable rendering for `bossctl work proposals show`: every stored
/// field, including the payload pretty-printed (falling back to the raw
/// string if it somehow isn't valid JSON — the column has no `CHECK`
/// constraint, matching every sibling enum-as-TEXT column in this table).
fn print_proposal_detail(proposal: &WorkerProposal) {
    println!("id:            {}", proposal.id);
    println!("kind:          {}", proposal.kind);
    println!("state:         {}", proposal.state);
    println!("execution_id:  {}", proposal.execution_id);
    println!("work_item_id:  {}", proposal.work_item_id.as_deref().unwrap_or("-"));
    println!("created_at:    {}", proposal.created_at);
    println!("idempotency:   {}", proposal.idempotency_key);
    println!(
        "decided_by:    {}",
        proposal
            .decided_by
            .map(|d| d.to_string())
            .unwrap_or_else(|| "-".to_owned())
    );
    println!("decided_at:    {}", proposal.decided_at.as_deref().unwrap_or("-"));
    println!(
        "decision_reason: {}",
        proposal.decision_reason.as_deref().unwrap_or("-")
    );
    println!("applied_ref:   {}", proposal.applied_ref.as_deref().unwrap_or("-"));
    println!("payload:");
    match serde_json::from_str::<serde_json::Value>(&proposal.payload_json) {
        Ok(value) => println!(
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| proposal.payload_json.clone())
        ),
        Err(_) => println!("{}", proposal.payload_json),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use boss_engine::work::{
        CreateChoreInput, CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus,
        SubmitWorkerProposalInput, WorkDb,
    };
    use boss_protocol::ProposalKind;
    use boss_work_db_fixtures::WorkDbFixtures;

    use crate::resolve_db_path;

    use super::{truncation_note, work_proposals_list_from_db, work_proposals_show_from_db};

    /// Minimal RAII scratch-directory guard — this crate has no `tempfile`
    /// dev-dependency, so this is the cheapest way to clean up a real,
    /// file-backed `WorkDb` without adding one just for a smoke test.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("bossctl-proposals-test-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// End-to-end smoke test against a real, file-backed `state.db`: seeds a
    /// product/chore/execution, submits a proposal through the same
    /// `WorkDb::submit_worker_proposal` write path `boss propose` uses, then
    /// calls the exact `work_proposals_list`/`work_proposals_show` functions
    /// `bossctl`'s CLI dispatches to. `bossctl`'s compiled binary is not
    /// exercised here; this covers the dispatch functions and the real
    /// `WorkDb` query path they call.
    #[test]
    fn list_and_show_round_trip_against_a_real_db() {
        let scratch = ScratchDir::new("round-trip");
        let db = WorkDb::open(scratch.0.join("state.db")).unwrap();

        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Proposals Smoke")
                    .repo_remote_url("git@github.com:spinyfin/mono.git")
                    .build(),
            )
            .unwrap();
        let chore = db
            .fixture_chore(
                CreateChoreInput::builder()
                    .product_id(product.id)
                    .name("Smoke chore")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();

        let outcome = db
            .submit_worker_proposal_with_liveness(
                SubmitWorkerProposalInput {
                    execution_id: &execution.id,
                    work_item_id: &chore.id,
                    kind: ProposalKind::Blocked,
                    payload_json: r#"{"reason":"smoke test"}"#,
                    idempotency_key: "smoke-1",
                },
                &|_| false,
            )
            .unwrap()
            .unwrap();

        assert_eq!(
            resolve_db_path(Some(scratch.0.clone())).unwrap(),
            scratch.0.join("state.db")
        );
        let listed = db
            .list_worker_proposals(Some(&execution.id), None, None, None, Some(50))
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, outcome.proposal.id);
        assert_eq!(
            db.get_worker_proposal(&outcome.proposal.id).unwrap().payload_json,
            r#"{"reason":"smoke test"}"#
        );

        println!(
            "=== bossctl work proposals list --execution-id {} --json ===",
            execution.id
        );
        work_proposals_list_from_db(
            true,
            Some(scratch.0.clone()),
            Some(execution.id.clone()),
            None,
            None,
            None,
            Some(50),
        )
        .unwrap();

        println!("=== bossctl work proposals show {} --json ===", outcome.proposal.id);
        work_proposals_show_from_db(true, Some(scratch.0.clone()), &outcome.proposal.id).unwrap();
    }

    #[test]
    fn capped_list_emits_a_truncation_note() {
        assert_eq!(
            truncation_note(Some(50), 50).as_deref(),
            Some("note: showing the newest 50 proposals; pass --limit 0 for the full ledger")
        );
        assert_eq!(truncation_note(Some(50), 49), None);
        assert_eq!(truncation_note(None, 50), None);
    }
}
