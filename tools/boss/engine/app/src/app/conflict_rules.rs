//! `FrontendRequest::GetConflictRules` handler: the per-path conflict rules
//! (recipes and keep-both rules) Boss is configured with, for a worker that
//! needs to know which conflicted paths a configured rule already covers.
//!
//! The rules live in Boss's own state directory, which workers must not read.
//! The engine parses them with the same loader rung 0 of the conflict ladder
//! uses and returns the parsed rules, attributing the caller exactly as
//! `GetPrBody` does. The reply also carries the `conflict_divergence_repair`
//! kill switch, which the worker's resolver cannot read itself.

use super::proposals::{attribute_caller, send_rejection};
use super::*;

pub(super) async fn handle_get_conflict_rules(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::GetConflictRules { run_id, .. } = req else {
        unreachable!()
    };

    if let Err(error) = attribute_caller(&server_state, &work_db, peer_pid, &run_id) {
        tracing::warn!(
            run_id = %run_id,
            peer_pid = ?peer_pid,
            code = %error.code,
            "get_conflict_rules rejected: attribution failed",
        );
        return send_rejection(&sink, &request_id, error);
    }

    let mut rules = boss_engine_runtime::conflict_ladder::conflict_rules_view(&work_db);
    rules.forget_leftover_bookmarks = server_state
        .feature_flags
        .is_enabled(boss_feature_flags::EXPIRED_BOOKMARK_CLEANUP_FLAG);
    let repair_divergence = server_state.feature_flags.is_enabled("conflict_divergence_repair");
    send_response(
        &sink,
        &request_id,
        FrontendEvent::ConflictRulesResult {
            rules,
            repair_divergence,
        },
    );
}
