//! Operator recovery; policy and preservation live in the engine runtime.
use super::*;
use boss_engine_runtime::startup_pane_reconcile::{PanePresence, PanePresenceOracle};

pub(super) async fn handle(ctx: Dispatch, request: FrontendRequest) {
    let FrontendRequest::ClearPredecessor {
        work_item_id,
        discard_predecessor_work,
    } = request
    else {
        unreachable!()
    };
    let result = async {
        anyhow::ensure!(
            ctx.server_state.authorize_rpc(RpcTier::AppOrBoss, ctx.peer_pid)
                && !ctx.server_state.authorize_rpc(RpcTier::Worker, ctx.peer_pid)
                && !ctx.server_state.authorize_rpc(RpcTier::Progression, ctx.peer_pid),
            "clear-predecessor requires operator authority"
        );
        let state = &ctx.server_state;
        let id = state.resolve_work_item_id(&work_item_id).await?;
        let (successor, prior) = boss_engine_runtime::clear_predecessor::predecessor(&state.work_db, &id)?;
        let adapter = match state.work_db.latest_run_host_for_execution(&prior.id)?.as_deref() {
            None | Some("local") => state.execution_coordinator.host_adapter(),
            Some(host) => {
                boss_engine_completion::remote_host::resolve_host_adapter(
                    &state.work_db,
                    state.execution_coordinator.host_adapter_provider().as_ref(),
                    host,
                )
                .await?
            }
        };
        let panes = OperatorPanes {
            state,
            local: adapter.host_id() == "local",
        };
        let actor = format!(
            "{} (peer pid {:?})",
            resolve_status_actor(state, ctx.peer_pid),
            ctx.peer_pid
        );
        let message = boss_engine_runtime::clear_predecessor::clear(
            &state.work_db,
            &successor,
            adapter.as_ref(),
            &panes,
            &boss_engine_runtime::workspace_lease_release::HostOccupancy,
            &actor,
            discard_predecessor_work,
        )
        .await?;
        state.execution_coordinator.kick();
        Ok::<_, anyhow::Error>(message)
    }
    .await;
    match result {
        Ok(message) => send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::PredecessorCleared { message },
        ),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, format!("{error:#}")),
    }
}

struct OperatorPanes<'a> {
    state: &'a ServerState,
    local: bool,
}

#[async_trait::async_trait]
impl PanePresenceOracle for OperatorPanes<'_> {
    async fn pane_presence(&self, execution_id: &str) -> PanePresence {
        if self
            .state
            .live_worker_states
            .snapshot()
            .iter()
            .any(|row| row.run_id == execution_id)
        {
            return PanePresence::Present;
        }
        if !self.local {
            // The runtime separately requires confirmed remote PID death.
            return PanePresence::Absent;
        }
        match self.local_presence(execution_id).await {
            Ok(presence) => presence,
            Err(error) => PanePresence::Undetermined {
                reason: format!("{error:#}"),
            },
        }
    }
}

impl OperatorPanes<'_> {
    async fn local_presence(&self, execution_id: &str) -> Result<PanePresence> {
        let identity = self.state.work_db.tmux_identity_for_execution(execution_id)?;
        let current = boss_tmux::Tmux::resolve(&self.state.tmux_socket_path)?;
        let mut servers = vec![current.clone()];
        if let Some(identity) = &identity {
            if identity.server_label == boss_tmux::SERVER_LABEL {
                servers.push(boss_tmux::Tmux::for_legacy_label_server(current.program())?);
            } else if identity.server_label != current.server_identity() {
                servers.push(boss_tmux::Tmux::from_path_with_socket(
                    current.program(),
                    &identity.server_label,
                )?);
            }
        }
        for tmux in servers {
            for session in tmux.list_sessions().await? {
                let matches_identity = identity
                    .as_ref()
                    .is_some_and(|id| id.server_label == tmux.server_identity() && id.session_name == session.name);
                let matches_run =
                    tmux.show_environment(&session.name, "BOSS_RUN_ID").await?.as_deref() == Some(execution_id);
                if (matches_identity || matches_run)
                    && tmux
                        .display_message(&session.name, boss_tmux::DisplayField::PaneDead)
                        .await?
                        != "1"
                {
                    return Ok(PanePresence::Present);
                }
            }
        }
        Ok(PanePresence::Absent)
    }
}
