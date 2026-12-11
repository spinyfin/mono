//! The unavailable cases are the point of this feature, so they carry
//! most of the coverage here: every one of them must stay *distinct*, and
//! none of them may ever degrade into a plausible-looking product. A
//! wrong-product answer resolves successfully to a real row for the wrong
//! work item, which is worse than no answer at all.

use super::*;
use crate::app::selected_product::{handle_get_selected_product, handle_report_selected_product};
use boss_protocol::SelectedProductState;

/// A `Dispatch` addressed to `session_id` from `peer_pid`, the two inputs the
/// two handlers gate on: the report handler trusts only the registered app
/// session, and the read handler trusts only the app/Boss subtree.
fn dispatch_for(
    state: &Arc<ServerState>,
    sink: &Arc<SessionSink>,
    session_id: &str,
    peer_pid: Option<libc::pid_t>,
) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id(session_id)
        .request_id("req-1")
        .maybe_peer_pid(peer_pid)
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let response = sink.next().await.expect("handler must send a response").payload;
    assert!(
        sink.next().await.is_none(),
        "handler must send exactly one response, got a second",
    );
    response
}

#[tokio::test]
async fn no_app_session_reports_app_not_connected() {
    let (server_state, _dir) = test_server_state();
    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::AppNotConnected,
    );
}

/// The single-product case is where a "sensible default" would be most
/// tempting, and is exactly where it must not happen: nothing about a
/// product existing says the operator has it on screen.
#[tokio::test]
async fn no_app_session_does_not_fall_back_to_the_only_product() {
    let (server_state, _dir) = test_server_state();
    boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "only-product");
    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::AppNotConnected,
    );
}

#[tokio::test]
async fn registered_app_that_has_not_reported_yields_no_selection() {
    let (server_state, _dir) = test_server_state();
    boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "only-product");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::NoSelection,
    );
}

#[tokio::test]
async fn reported_product_is_resolved_to_id_name_and_slug() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    assert!(
        server_state
            .record_selected_product("session-app", Some(product.id.clone()))
            .await
    );

    let state = server_state.selected_product_state().await;
    let SelectedProductState::Selected {
        product_id,
        name,
        slug,
        reported_at,
    } = state
    else {
        panic!("expected a selected product, got {state:?}");
    };
    assert_eq!(product_id, product.id);
    assert_eq!(name, product.name);
    assert_eq!(slug, product.slug);
    assert!(
        boss_engine_utils::iso8601::parse_iso8601_to_epoch(&reported_at).is_some_and(|secs| secs > 0),
        "report should carry a real ISO-8601 timestamp, got {reported_at:?}",
    );
}

#[tokio::test]
async fn ambiguous_short_ids_error_even_with_a_selected_product() {
    let (server_state, _dir) = test_server_state();
    let first = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "first");
    let selected = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "selected");
    let first_task =
        boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &first.id, "first row");
    let selected_task =
        boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &selected.id, "selected row");
    assert_eq!(first_task.short_id, selected_task.short_id);
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    assert!(
        server_state
            .record_selected_product("session-app", Some(selected.id))
            .await
    );

    let reader = server_state.work_db.reader().unwrap();
    for selector in [
        boss_protocol::short_id_wire_form(selected_task.short_id.unwrap()),
        selected_task.short_id.unwrap().to_string(),
    ] {
        let results = [
            server_state.resolve_work_item_id(&selector).await,
            server_state.resolve_work_item_id_with_db(&reader, &selector).await,
            server_state.resolve_work_item_id_including_deleted(&selector).await,
        ];
        for result in results {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("ambiguous"), "{err}");
            assert!(err.contains(&first_task.id) && err.contains(&selected_task.id), "{err}");
        }
    }
    let explicit = format!("{}/{}", first.slug, first_task.short_id.unwrap());
    assert_eq!(
        server_state.resolve_work_item_id(&explicit).await.unwrap(),
        first_task.id
    );
}

#[tokio::test]
async fn missing_bare_short_id_names_the_selected_product() {
    let (server_state, _dir) = test_server_state();
    // Named distinctively so the assertion below can't pass by
    // coincidence of the fixture happening to share a word with the
    // product-selection vocabulary itself.
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    assert!(
        server_state
            .record_selected_product("session-app", Some(product.id))
            .await
    );

    let other = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "boss");
    let task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &other.id, "other row");
    for include_deleted in [false, true] {
        if include_deleted {
            server_state.work_db.delete_work_item(&task.id).unwrap();
        }
        for n in [task.short_id.unwrap(), 999_999] {
            let selector = boss_protocol::short_id_wire_form(n);
            let result = if include_deleted {
                server_state.resolve_work_item_id_including_deleted(&selector).await
            } else {
                server_state.resolve_work_item_id(&selector).await
            };
            let err = result.unwrap_err().to_string();
            assert!(err.contains("selected in the app"), "{err}");
            assert!(err.contains("in product flunge"), "{err}");
            assert!(err.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER), "{err}");
            if n == 999_999 {
                assert!(!err.contains("did you mean"), "{err}");
            } else {
                assert!(err.contains(&format!("did you mean {}/{}?", other.slug, n)), "{err}");
            }
        }
    }
}

/// When the app is not connected at all, a bare short id that is unique
/// across every product must still resolve — the old global-resolution
/// contract (`resolve_short_id_item`, tools/boss/cli/src/data.rs) that
/// `boss task show T<n>` with the app closed depends on.
#[tokio::test]
async fn bare_short_id_resolves_globally_when_app_is_not_connected() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    let task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &product.id, "row");

    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::AppNotConnected,
    );
    let selector = boss_protocol::short_id_wire_form(task.short_id.unwrap());
    assert_eq!(server_state.resolve_work_item_id(&selector).await.unwrap(), task.id);
}

/// Same as above, but for an app that is connected and simply has not
/// (yet) reported a selection — a distinct state from `AppNotConnected`
/// that must fall back the same way.
#[tokio::test]
async fn bare_short_id_resolves_globally_with_no_selection_reported() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    let task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &product.id, "row");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;

    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::NoSelection,
    );
    let selector = boss_protocol::short_id_wire_form(task.short_id.unwrap());
    assert_eq!(server_state.resolve_work_item_id(&selector).await.unwrap(), task.id);
}

/// A canonical `task_…` id bypasses short-id scoping entirely, with or
/// without a selection — the PR that introduced this resolver claims this
/// is unchanged behaviour, so it needs a regression test.
#[tokio::test]
async fn canonical_id_resolves_unchanged_regardless_of_selection() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    let task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &product.id, "row");

    assert_eq!(server_state.resolve_work_item_id(&task.id).await.unwrap(), task.id);

    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    assert!(
        server_state
            .record_selected_product("session-app", Some(product.id))
            .await
    );
    assert_eq!(server_state.resolve_work_item_id(&task.id).await.unwrap(), task.id);
}

/// `resolve_work_item_id_including_deleted` for a short id that has no row (live
/// or tombstoned) in the selected product must report a clean not-found
/// error, not an unresolved `prod_…/N` selector handed to the DB (which
/// previously misclassified as a product and bailed with "products are
/// archived, not soft-deleted").
#[tokio::test]
async fn restore_missing_short_id_in_selected_product_is_not_found() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    assert!(
        server_state
            .record_selected_product("session-app", Some(product.id))
            .await
    );

    let selector = boss_protocol::short_id_wire_form(999_999);
    let err = server_state
        .resolve_work_item_id_including_deleted(&selector)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("in product flunge"), "unexpected error: {err}");
    assert!(
        err.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER),
        "unexpected error: {err}",
    );
    assert!(
        !err.contains("archived"),
        "must not fall through to the product-classification error: {err}",
    );
}

/// With no selected product at all, restore falls back to global
/// resolution just like `resolve_work_item_id` does — this is the exact
/// path `delete_then_restore_round_trip_through_engine`
/// (tools/boss/engine/core/tests/work_crud.rs) exercises with no app
/// session registered.
#[tokio::test]
async fn restore_resolves_globally_when_no_product_is_selected() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    let task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &product.id, "row");
    server_state.work_db.delete_work_item(&task.id).unwrap();

    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::AppNotConnected,
    );
    let selector = boss_protocol::short_id_wire_form(task.short_id.unwrap());
    assert_eq!(
        server_state
            .resolve_work_item_id_including_deleted(&selector)
            .await
            .unwrap(),
        task.id
    );
}

/// A deleted task's short id still resolves for restore — the whole
/// point of the restore-scoped resolver is to see tombstoned rows the
/// live-only resolvers filter out.
#[tokio::test]
async fn restore_resolves_a_tombstoned_short_id_in_the_selected_product() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    let task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &product.id, "row");
    server_state.work_db.delete_work_item(&task.id).unwrap();
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    assert!(
        server_state
            .record_selected_product("session-app", Some(product.id))
            .await
    );

    let selector = boss_protocol::short_id_wire_form(task.short_id.unwrap());
    assert_eq!(
        server_state
            .resolve_work_item_id_including_deleted(&selector)
            .await
            .unwrap(),
        task.id
    );
}

/// A typed primary id (`task_…`) naming a tombstoned row still resolves
/// through the widened dependency-verb resolver, with no app session or
/// selected product involved at all — this is the shape `depend rm`
/// sends once it has already resolved a friendly selector to a primary
/// id. A plain live-only existence check (as used by the ordinary
/// `resolve_work_item_id`) would reject this as not-found.
#[tokio::test]
async fn typed_id_resolves_including_deleted_with_no_selection() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    let task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &product.id, "row");
    server_state.work_db.delete_work_item(&task.id).unwrap();

    assert_eq!(
        server_state
            .resolve_work_item_id_including_deleted(&task.id)
            .await
            .unwrap(),
        task.id
    );
}

/// A typo'd typed id must still be reported as not-found rather than
/// passed through as a silent no-op — the widened resolver only relaxes
/// the *tombstone* filter, not existence itself.
#[tokio::test]
async fn typed_id_typo_is_still_not_found_including_deleted() {
    let (server_state, _dir) = test_server_state();
    let err = server_state
        .resolve_work_item_id_including_deleted("task_does_not_exist")
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER),
        "unexpected error: {err}",
    );
}

/// A cross-product `slug/n` selector must still resolve through the
/// widened dependency-verb resolver — it is not a bare `ShortId`, so it
/// must not be silently forwarded unresolved the way a plain restore
/// selector would be for any non-short-id shape.
#[tokio::test]
async fn product_scoped_selector_resolves_including_deleted() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    let task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &product.id, "row");
    server_state.work_db.delete_work_item(&task.id).unwrap();

    let selector = format!("{}/{}", product.slug, task.short_id.unwrap());
    assert_eq!(
        server_state
            .resolve_work_item_id_including_deleted(&selector)
            .await
            .unwrap(),
        task.id
    );
}

/// An app that reports "nothing selected" is not the same as an app that
/// has not reported — but neither is an answer, so both land on
/// `NoSelection` rather than on a product.
#[tokio::test]
async fn explicitly_reported_none_yields_no_selection() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state
        .record_selected_product("session-app", Some(product.id))
        .await;
    server_state.record_selected_product("session-app", None).await;

    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::NoSelection,
    );
}

#[tokio::test]
async fn deleted_product_yields_product_unknown_naming_the_id() {
    let (server_state, _dir) = test_server_state();
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state
        .record_selected_product("session-app", Some("prod_vanished".into()))
        .await;

    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::ProductUnknown {
            product_id: "prod_vanished".into(),
        },
    );
}

/// Only the registered app session may report. Any other connected
/// session — a CLI, a worker — is refused, which is what stops this from
/// becoming a back door for driving the UI's chooser.
#[tokio::test]
async fn report_from_a_non_app_session_is_rejected_and_changes_nothing() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state
        .record_selected_product("session-app", Some(product.id.clone()))
        .await;

    assert!(
        !server_state
            .record_selected_product("session-cli", Some("prod_attacker".into()))
            .await,
        "a non-app session must not be able to report a selection",
    );
    assert_eq!(
        server_state.selected_product_state().await.product_id(),
        Some(product.id.as_str())
    );
}

#[tokio::test]
async fn report_with_no_app_session_at_all_is_rejected() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    assert!(
        !server_state
            .record_selected_product("session-cli", Some(product.id))
            .await
    );
    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::AppNotConnected,
    );
}

/// A selection describes a running UI. When the app disconnects the
/// selection must go with it — otherwise a query made after the operator
/// quit Boss answers with whatever was last on screen.
#[tokio::test]
async fn dropping_the_app_session_clears_the_selection() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state
        .record_selected_product("session-app", Some(product.id))
        .await;

    server_state.drop_app_session_if_matches("session-app").await;
    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::AppNotConnected,
    );

    // And a fresh app must report for itself rather than inheriting the
    // dead session's answer.
    server_state
        .register_app_session("session-app-2".into(), make_session_sink())
        .await;
    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::NoSelection,
    );
}

/// An app relaunching against a surviving engine re-registers under a new
/// session id. Its predecessor's selection is not evidence about what the
/// new app is showing.
#[tokio::test]
async fn re_registering_replaces_rather_than_inherits_the_selection() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state
        .record_selected_product("session-app", Some(product.id.clone()))
        .await;

    server_state
        .register_app_session("session-app-2".into(), make_session_sink())
        .await;
    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::NoSelection,
    );

    // The old session id must not be able to resurrect its report either.
    assert!(
        !server_state
            .record_selected_product("session-app", Some(product.id.clone()))
            .await
    );
    assert_eq!(
        server_state.selected_product_state().await,
        SelectedProductState::NoSelection,
    );

    server_state
        .record_selected_product("session-app-2", Some(product.id.clone()))
        .await;
    assert_eq!(
        server_state.selected_product_state().await.product_id(),
        Some(product.id.as_str()),
    );
}

/// Reading is read-only: repeated queries never mutate what was reported.
#[tokio::test]
async fn reading_the_state_does_not_consume_or_change_it() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state
        .record_selected_product("session-app", Some(product.id.clone()))
        .await;

    let first = server_state.selected_product_state().await;
    let second = server_state.selected_product_state().await;
    assert_eq!(first, second);
    assert_eq!(first.product_id(), Some(product.id.as_str()));
}

// ── The RPC handlers ────────────────────────────────────────────────────────
//
// The tests above drive `ServerState` directly. These drive the two handlers,
// which is where the authorization gate, the rejection ack, and the reply
// shape live — none of which exist below the handler boundary.

/// The read is gated on the caller being in the app/Boss subtree. Without a
/// test here, deleting that gate would leave every other test still green.
///
/// A worker pane is the sibling-process adversary `RpcTier::AppOrBoss`
/// excludes, so it is what this uses for a peer outside the subtree: a
/// registered worker pid, with a different pid installed as the Boss trust
/// root so the permissive no-trust-roots path does not apply. Both are real
/// sibling processes: the registry only honours a worker whose live process
/// still matches the start time recorded at registration.
#[tokio::test]
async fn get_from_outside_the_app_or_boss_subtree_is_refused() {
    struct Sleeper(std::process::Child);
    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let sleeper = || Sleeper(std::process::Command::new("/bin/sleep").arg("60").spawn().unwrap());
    let (boss, worker) = (sleeper(), sleeper());

    let (server_state, _dir) = test_server_state();
    server_state.set_boss_pid(boss.0.id() as libc::pid_t);
    let worker_pid = worker.0.id() as libc::pid_t;
    server_state.worker_registry.register(worker_pid, "exec-worker-test");

    let sink = make_session_sink();
    handle_get_selected_product(
        dispatch_for(&server_state, &sink, "session-worker", Some(worker_pid)),
        FrontendRequest::GetSelectedProduct,
    )
    .await;

    let FrontendEvent::Error { message } = sole_response(&sink).await else {
        panic!("a caller outside the app/Boss subtree must be refused");
    };
    assert!(
        message.contains("app or Boss authority"),
        "the refusal must name the missing authority, got {message:?}",
    );
}

/// The authorized read answers with exactly one `SelectedProductResult`
/// carrying the resolved state — not the raw reported id.
#[tokio::test]
async fn authorized_get_replies_with_the_resolved_state() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state
        .record_selected_product("session-app", Some(product.id.clone()))
        .await;

    let sink = make_session_sink();
    handle_get_selected_product(
        dispatch_for(&server_state, &sink, "session-app", None),
        FrontendRequest::GetSelectedProduct,
    )
    .await;

    let FrontendEvent::SelectedProductResult { state } = sole_response(&sink).await else {
        panic!("the read must answer with a SelectedProductResult");
    };
    let SelectedProductState::Selected {
        product_id,
        name,
        slug,
        reported_at,
    } = state
    else {
        panic!("expected the resolved selection, got {state:?}");
    };
    assert_eq!(product_id, product.id);
    assert_eq!(name, product.name);
    assert_eq!(slug, product.slug);
    assert!(
        boss_engine_utils::iso8601::parse_iso8601_to_epoch(&reported_at).is_some(),
        "the reply must carry the report's ISO-8601 timestamp, got {reported_at:?}",
    );
}

/// A rejected report is acknowledged as rejected rather than silently
/// dropped: `accepted: false` is the only signal a caller gets that its
/// report did not take, and nothing may change behind it.
#[tokio::test]
async fn report_from_a_non_app_session_is_acked_as_not_accepted() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state
        .record_selected_product("session-app", Some(product.id.clone()))
        .await;

    let sink = make_session_sink();
    handle_report_selected_product(
        dispatch_for(&server_state, &sink, "session-cli", None),
        FrontendRequest::ReportSelectedProduct {
            product_id: Some("prod_attacker".into()),
        },
    )
    .await;

    let response = sole_response(&sink).await;
    assert!(
        matches!(response, FrontendEvent::SelectedProductReported { accepted: false }),
        "a rejected report must be acked as not accepted, got {response:?}",
    );
    assert_eq!(
        server_state.selected_product_state().await.product_id(),
        Some(product.id.as_str()),
        "a rejected report must leave the recorded selection untouched",
    );
}

fn mark_done(db: &boss_work_db::WorkDb, id: &str) {
    db.update_work_item(
        id,
        boss_protocol::WorkItemPatch {
            status: Some("done".into()),
            ..Default::default()
        },
    )
    .unwrap();
}

async fn complete_reveal(server_state: &Arc<ServerState>, sink: &Arc<SessionSink>, expected_id: &str) -> String {
    let envelope = tokio::time::timeout(std::time::Duration::from_secs(5), sink.next())
        .await
        .expect("reveal should enqueue an app request promptly")
        .expect("an EngineRequest event should be enqueued");
    let request_id = match &envelope.payload {
        FrontendEvent::EngineRequest { request_id, request } => {
            let boss_protocol::EngineToAppRequest::RevealWorkItem(input) = request else {
                panic!("expected a RevealWorkItem request, got {request:?}");
            };
            assert_eq!(input.work_item_id, expected_id);
            request_id.clone()
        }
        other => panic!("expected EngineRequest, got {other:?}"),
    };
    server_state
        .deliver_app_response(
            "session-app",
            &request_id,
            boss_protocol::EngineToAppResponse::RevealWorkItem {
                result: Ok(boss_protocol::RevealWorkItemResult::default()),
            },
        )
        .await;
    request_id
}

/// Two live rows that share a short id stay ambiguous even when the app is
/// viewing one of those products. The chooser is not a reveal fallback.
#[tokio::test]
async fn reveal_work_item_selected_product_does_not_break_a_live_tie() {
    let (server_state, _dir) = test_server_state();
    let boss_product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "Boss");
    let other_product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    let boss_task =
        boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &boss_product.id, "boss row");
    let other_task =
        boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &other_product.id, "flunge row");
    assert_eq!(boss_task.short_id, other_task.short_id);

    let sink = make_session_sink();
    server_state
        .register_app_session("session-app".into(), sink.clone())
        .await;
    assert!(
        server_state
            .record_selected_product("session-app", Some(other_product.id.clone()))
            .await
    );

    let selector = boss_protocol::short_id_wire_form(other_task.short_id.unwrap());
    let err = server_state.reveal_work_item(&selector).await.unwrap_err();
    assert!(
        matches!(err, RevealItemError::Ambiguous { .. }),
        "viewing one product must not silently pick its live row, got {err:?}"
    );

    let qualified = format!("{}/{}", other_product.slug, other_task.short_id.unwrap());
    server_state
        .record_selected_product("session-app", Some(boss_product.id))
        .await;
    let server_clone = server_state.clone();
    let reveal = tokio::spawn(async move { server_clone.reveal_work_item(&qualified).await });
    complete_reveal(&server_state, &sink, &other_task.id).await;
    let revealed_id = reveal.await.expect("reveal_work_item task panicked").expect("reveal");
    assert_eq!(
        revealed_id, other_task.id,
        "must reveal the explicitly qualified row, regardless of the app's selected product"
    );

    let qualified_prefixed = format!("{}/T{}", other_product.slug, other_task.short_id.unwrap());
    let server_clone = server_state.clone();
    let reveal = tokio::spawn(async move { server_clone.reveal_work_item(&qualified_prefixed).await });
    complete_reveal(&server_state, &sink, &other_task.id).await;
    let revealed_id = reveal.await.expect("reveal_work_item task panicked").expect("reveal");
    assert_eq!(
        revealed_id, other_task.id,
        "slug/T<n> must identify the same row as slug/n"
    );
}

/// Completed and live rows sharing a short id stay ambiguous regardless of
/// the app's selected product or dispatch focus.
#[tokio::test]
async fn reveal_work_item_mixed_status_across_products_stays_ambiguous() {
    let (server_state, _dir) = test_server_state();
    let boss = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "Boss");
    let isse = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "isse");
    let boss_task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &boss.id, "boss row");
    let isse_task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &isse.id, "isse row");
    assert_eq!(boss_task.short_id, isse_task.short_id);
    mark_done(&server_state.work_db, &boss_task.id);

    let sink = make_session_sink();
    server_state
        .register_app_session("session-app".into(), sink.clone())
        .await;
    assert!(
        server_state
            .record_selected_product("session-app", Some(boss.id.clone()))
            .await
    );
    let mut focus = boss_protocol::DispatchFocus::default();
    focus.product_ids.insert(boss.id.clone());
    server_state.execution_coordinator.restore_dispatch_focus(focus);

    let selector = boss_protocol::short_id_wire_form(isse_task.short_id.unwrap());
    let err = server_state.reveal_work_item(&selector).await.unwrap_err();
    match err {
        RevealItemError::Ambiguous { candidates, .. } => {
            let ids: Vec<&str> = candidates.iter().map(|c| c.id.as_str()).collect();
            assert_eq!(
                ids,
                vec![isse_task.id.as_str(), boss_task.id.as_str()],
                "mixed-status tie must stay ambiguous with the live candidate ordered first"
            );
        }
        other => panic!("expected Ambiguous picker, got {other:?}"),
    }
}

/// With no selected product and two live candidates, dispatch focus must not
/// silently break the tie — the reveal stays ambiguous for the picker.
#[tokio::test]
async fn reveal_work_item_dispatch_focus_does_not_break_unselected_tie() {
    let (server_state, _dir) = test_server_state();
    let boss = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "Boss");
    let isse = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "isse");
    let boss_task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &boss.id, "boss row");
    let isse_task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &isse.id, "isse row");
    assert_eq!(boss_task.short_id, isse_task.short_id);

    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    let mut focus = boss_protocol::DispatchFocus::default();
    focus.product_ids.insert(boss.id.clone());
    server_state.execution_coordinator.restore_dispatch_focus(focus);

    let selector = boss_protocol::short_id_wire_form(boss_task.short_id.unwrap());
    let err = server_state.reveal_work_item(&selector).await.unwrap_err();
    assert!(
        matches!(err, RevealItemError::Ambiguous { .. }),
        "dispatch focus alone must not resolve a tie, got {err:?}"
    );
}

/// With no selection, a single non-terminal candidate alongside done rows
/// still stays ambiguous for the picker, with the live row ordered first.
#[tokio::test]
async fn reveal_work_item_single_non_terminal_candidate_stays_ambiguous() {
    let (server_state, _dir) = test_server_state();
    let flunge = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "Flunge");
    let boss = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "Boss");
    let isse = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "isse");
    let flunge_task =
        boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &flunge.id, "flunge row");
    let boss_task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &boss.id, "boss row");
    let isse_task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &isse.id, "isse row");
    assert_eq!(flunge_task.short_id, boss_task.short_id);
    assert_eq!(boss_task.short_id, isse_task.short_id);
    mark_done(&server_state.work_db, &flunge_task.id);
    mark_done(&server_state.work_db, &boss_task.id);

    let sink = make_session_sink();
    server_state
        .register_app_session("session-app".into(), sink.clone())
        .await;

    let selector = boss_protocol::short_id_wire_form(isse_task.short_id.unwrap());
    let err = server_state.reveal_work_item(&selector).await.unwrap_err();
    match err {
        RevealItemError::Ambiguous { candidates, .. } => {
            assert_eq!(candidates.len(), 3);
            assert_eq!(
                candidates[0].id, isse_task.id,
                "live candidate should appear first in the picker"
            );
            let ids: Vec<&str> = candidates.iter().map(|c| c.id.as_str()).collect();
            assert!(ids.contains(&flunge_task.id.as_str()), "{ids:?}");
            assert!(ids.contains(&boss_task.id.as_str()), "{ids:?}");
        }
        other => panic!("expected Ambiguous picker, got {other:?}"),
    }
}

/// Two live rows and no product hint stay ambiguous: picker, not a CLI error.
#[tokio::test]
async fn reveal_work_item_true_ambiguity_is_a_picker() {
    let (server_state, _dir) = test_server_state();
    let boss = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "Boss");
    let isse = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "isse");
    let boss_task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &boss.id, "boss row");
    let isse_task = boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &isse.id, "isse row");
    assert_eq!(boss_task.short_id, isse_task.short_id);

    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;

    let selector = boss_protocol::short_id_wire_form(boss_task.short_id.unwrap());
    let err = server_state.reveal_work_item(&selector).await.unwrap_err();
    match err {
        RevealItemError::Ambiguous {
            selector: got,
            message,
            candidates,
        } => {
            assert_eq!(got, selector);
            assert_eq!(message, format!("{selector} exists in Boss and isse — which one?"));
            assert!(!message.contains("task_"));
            assert!(!message.contains("prod_"));
            assert!(!message.contains("--product"));
            assert!(!message.to_lowercase().contains("friendly"));
            assert_eq!(candidates.len(), 2);
            let names: Vec<&str> = candidates.iter().map(|c| c.product.display_name()).collect();
            assert!(names.contains(&"Boss") && names.contains(&"isse"), "{names:?}");
            let slugs: Vec<&str> = candidates.iter().map(|c| c.product.slug.as_str()).collect();
            assert!(
                slugs.contains(&boss.slug.as_str()) && slugs.contains(&isse.slug.as_str()),
                "{slugs:?}"
            );
        }
        other => panic!("expected Ambiguous picker, got {other:?}"),
    }
}

/// A globally unique bare short id (`T<n>`) reveals its item even when a
/// different product is currently selected in the app.
#[tokio::test]
async fn reveal_work_item_resolves_unique_short_id_in_other_product_than_selected() {
    let (server_state, _dir) = test_server_state();
    let selected_product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "isse");
    let other_product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "boss");
    // Give `selected_product` short_id 1 and `other_product` short_id 1 + 2 so
    // `other_task_two`'s short_id exists only in `other_product`.
    let _selected_task =
        boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &selected_product.id, "isse row");
    let _other_task_one =
        boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &other_product.id, "boss row 1");
    let other_task_two =
        boss_engine_runtime::test_support::create_test_chore(&server_state.work_db, &other_product.id, "boss row 2");
    let unique_short_id = other_task_two.short_id.unwrap();
    assert_ne!(unique_short_id, 1);

    let sink = make_session_sink();
    server_state
        .register_app_session("session-app".into(), sink.clone())
        .await;
    assert!(
        server_state
            .record_selected_product("session-app", Some(selected_product.id))
            .await
    );

    let selector = boss_protocol::short_id_wire_form(unique_short_id);
    let server_clone = server_state.clone();
    let reveal = tokio::spawn(async move { server_clone.reveal_work_item(&selector).await });

    let envelope = tokio::time::timeout(std::time::Duration::from_secs(5), sink.next())
        .await
        .expect("reveal should enqueue an app request promptly")
        .expect("an EngineRequest event should be enqueued");
    let request_id = match &envelope.payload {
        FrontendEvent::EngineRequest { request_id, request } => {
            let boss_protocol::EngineToAppRequest::RevealWorkItem(input) = request else {
                panic!("expected a RevealWorkItem request, got {request:?}");
            };
            assert_eq!(input.work_item_id, other_task_two.id);
            assert_eq!(input.product_id, other_product.id);
            request_id.clone()
        }
        other => panic!("expected EngineRequest, got {other:?}"),
    };
    server_state
        .deliver_app_response(
            "session-app",
            &request_id,
            boss_protocol::EngineToAppResponse::RevealWorkItem {
                result: Ok(boss_protocol::RevealWorkItemResult::default()),
            },
        )
        .await;

    let revealed_id = reveal
        .await
        .expect("reveal_work_item task panicked")
        .expect("reveal should succeed across products");
    assert_eq!(revealed_id, other_task_two.id);
}

#[tokio::test]
async fn report_from_the_app_session_is_acked_as_accepted_and_recorded() {
    let (server_state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;

    let sink = make_session_sink();
    handle_report_selected_product(
        dispatch_for(&server_state, &sink, "session-app", None),
        FrontendRequest::ReportSelectedProduct {
            product_id: Some(product.id.clone()),
        },
    )
    .await;

    let response = sole_response(&sink).await;
    assert!(
        matches!(response, FrontendEvent::SelectedProductReported { accepted: true }),
        "the registered app session's report must be accepted, got {response:?}",
    );
    assert_eq!(
        server_state.selected_product_state().await.product_id(),
        Some(product.id.as_str()),
    );
}

// ── The merge poller's active products ─────────────────────────────────────
//
// The poller probes a product's PRs in full only for the active products: the
// product selected in the app plus any named by dispatch focus. Singling out
// nothing must read as "every product is active", never as "no product is", or
// every row would be demoted at once.

async fn active_products(server_state: &Arc<ServerState>) -> Option<std::collections::HashSet<String>> {
    use boss_engine_merge_poller::ActiveProducts;
    crate::app::selected_product::PollerActiveProducts(Arc::downgrade(server_state))
        .active_product_ids()
        .await
}

#[tokio::test]
async fn no_selection_and_no_focus_single_out_no_product() {
    let (server_state, _dir) = test_server_state();
    boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "only-product");
    assert_eq!(active_products(&server_state).await, None, "no app connected");

    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    assert_eq!(
        active_products(&server_state).await,
        None,
        "app connected, nothing selected"
    );
}

#[tokio::test]
async fn the_selected_product_is_active() {
    let (server_state, _dir) = test_server_state();
    let selected = boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "flunge");
    boss_engine_runtime::test_support::create_test_product_named(&server_state.work_db, "mono");
    server_state
        .register_app_session("session-app".into(), make_session_sink())
        .await;
    server_state
        .record_selected_product("session-app", Some(selected.id.clone()))
        .await;

    assert_eq!(
        active_products(&server_state).await,
        Some([selected.id].into_iter().collect()),
    );
}

#[tokio::test]
async fn focused_products_and_the_products_of_focused_projects_are_active() {
    let (server_state, _dir) = test_server_state();
    let db = &server_state.work_db;
    let focused = boss_engine_runtime::test_support::create_test_product_named(db, "focused");
    let via_project = boss_engine_runtime::test_support::create_test_product_named(db, "via-project");
    boss_engine_runtime::test_support::create_test_product_named(db, "other");
    let project = db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: via_project.id.clone(),
            name: "Project".into(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let mut focus = boss_protocol::DispatchFocus::default();
    focus.product_ids.insert(focused.id.clone());
    focus.project_ids.insert(project.id);
    db.save_dispatch_focus(&focus).unwrap();

    assert_eq!(
        active_products(&server_state).await,
        Some([focused.id, via_project.id].into_iter().collect()),
    );
}

#[tokio::test]
async fn operator_question_rpc_surfaces_ambiguous_short_id_and_resolves_product_scoped_selector() {
    let (server_state, _dir) = test_server_state();
    let db = &server_state.work_db;
    let first = boss_engine_runtime::test_support::create_test_product_named(db, "mono");
    let second = boss_engine_runtime::test_support::create_test_product_named(db, "isse");
    let first_chore = boss_engine_runtime::test_support::create_test_chore(db, &first.id, "Mono item");
    let second_chore = boss_engine_runtime::test_support::create_test_chore(db, &second.id, "Isse item");
    assert_eq!(first_chore.short_id, Some(1));
    assert_eq!(second_chore.short_id, Some(1));

    let exec = boss_engine_runtime::test_support::create_ready_chore_execution(db, &second_chore.id);
    db.start_execution_run(&exec.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws-1")
        .unwrap();
    let question = boss_protocol::OperatorQuestion {
        text: "Proceed with reconciliation?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Context:\nConflict.\nYes:\nProceed.\nNo:\nStop.\nRecommendation:\nYes.".into(),
    };
    let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
        outcome: boss_protocol::RunDoneOutcome::Blocked,
        summary: "Waiting on decision".into(),
        question: Some(question.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    db.submit_worker_proposal(boss_engine_runtime::work::SubmitWorkerProposalInput {
        execution_id: &exec.id,
        work_item_id: &second_chore.id,
        kind: boss_protocol::ProposalKind::RunDone,
        payload_json: &payload,
        idempotency_key: "rpc-ambiguous-short-id",
    })
    .unwrap()
    .unwrap();
    db.record_worker_awaiting_operator_answer(&exec.id, "blocked", &question)
        .unwrap()
        .unwrap();

    // 1. An unscoped short id shared by two products must report short-id ambiguity
    //    rather than masking the resolver failure as `OperatorQuestionError::NotFound`.
    let sink = make_session_sink();
    crate::app::work_items::handle_operator_question(
        dispatch_for(&server_state, &sink, "session-cli", None),
        FrontendRequest::AnswerOperatorQuestion {
            id: "T1".into(),
            answer: boss_protocol::OperatorAnswer::YesNo { value: true },
            suppress_start: false,
        },
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::WorkError { message } => {
            assert!(message.contains("ambiguous"), "expected ambiguity error, got {message}");
            assert!(
                message.contains("product=mono") && message.contains("product=isse"),
                "{message}"
            );
        }
        other => panic!("expected WorkError for ambiguous bare short id, got {other:?}"),
    }

    // 2. Product-scoped `<slug>/<n>` resolves to `second_chore` and answers its question.
    let sink = make_session_sink();
    crate::app::work_items::handle_operator_question(
        dispatch_for(&server_state, &sink, "session-cli", None),
        FrontendRequest::AnswerOperatorQuestion {
            id: "isse/1".into(),
            answer: boss_protocol::OperatorAnswer::YesNo { value: true },
            suppress_start: false,
        },
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::WorkItemUpdated { item } => {
            assert_eq!(work_item_id(&item), second_chore.id);
        }
        other => panic!("expected WorkItemUpdated for isse/1, got {other:?}"),
    }
}
