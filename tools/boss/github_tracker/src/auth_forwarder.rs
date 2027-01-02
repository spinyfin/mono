//! The GitHub OAuth auth-state forwarder loop.
//!
//! Watches a [`GitHubAuthController`](crate::github_oauth::GitHubAuthController)'s state channel and does two jobs, each
//! on an explicit trigger rather than on every wake-up:
//!
//! - **Broadcast** the display-safe [`GitHubAuthStateDto`] — only when it
//!   differs from the last one broadcast.
//! - **Probe** the org/SSO state — once per authorization, when the state is
//!   `Authorized { org_state: Unknown }` for a token this loop has not yet
//!   probed. A probe that resolves back to `Unknown` (no GitHub-tracked
//!   product, `list_products` failing, every org probe erroring) is a
//!   *result*, not a reason to probe again: the loop parks on the watch
//!   channel until something outside it changes the state. Re-probing after
//!   that is the job of the explicit triggers — a fresh authorization
//!   (authorize, `restore_from_store`, after a disconnect), the on-demand
//!   recheck behind `GitHubAuthStatus`, or a product's tracker config
//!   changing — never a timer and never this loop's own write.
//!
//! The transport (broadcast) and the probe itself are injected as closures so
//! the loop stays free of engine types and can be driven deterministically.

use std::future::Future;

use boss_protocol::{GitHubAuthStateDto, OrgAuthState};

use crate::github_oauth::GitHubAuthState;

/// Run the forwarder until the controller's sender is dropped (the engine is
/// shutting down).
///
/// `rx` should be a receiver obtained *after* any boot-time
/// `restore_from_store`, so the first iteration sees the restored state.
/// `on_state` is the finite per-state pass: the engine registers that pass
/// and invokes it from this loop; tests call [`AuthForwarderState::observe`]
/// from the same callback.
pub async fn run_auth_forwarder<F, Fut>(mut rx: tokio::sync::watch::Receiver<GitHubAuthState>, mut on_state: F)
where
    F: FnMut(GitHubAuthState) -> Fut,
    Fut: Future<Output = ()>,
{
    loop {
        let state = rx.borrow_and_update().clone();
        on_state(state).await;
        if rx.changed().await.is_err() {
            break;
        }
    }
}

/// Deduplication state for one forwarder lifetime. [`observe`] is the finite
/// per-state pass the watch loop and the registered engine callback share.
#[derive(Default)]
pub struct AuthForwarderState {
    last_broadcast: Option<GitHubAuthStateDto>,
    probed_token: Option<String>,
}

impl AuthForwarderState {
    pub async fn observe<P, PF, B, BF>(&mut self, state: GitHubAuthState, probe: P, broadcast: B)
    where
        P: Fn(String) -> PF,
        PF: Future<Output = ()>,
        B: Fn(GitHubAuthStateDto) -> BF,
        BF: Future<Output = ()>,
    {
        let dto = state.to_dto();
        if self.last_broadcast.as_ref() != Some(&dto) {
            broadcast(dto.clone()).await;
            self.last_broadcast = Some(dto);
        }

        match &state {
            GitHubAuthState::Authorized {
                record,
                org_state: OrgAuthState::Unknown,
            } if self.probed_token.as_deref() != Some(record.token.as_str()) => {
                self.probed_token = Some(record.token.clone());
                probe(record.token.clone()).await;
            }
            GitHubAuthState::Authorized { .. } => {}
            _ => self.probed_token = None,
        }
    }
}

#[cfg(test)]
#[path = "auth_forwarder_tests.rs"]
mod tests;
