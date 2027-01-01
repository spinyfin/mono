//! Agent-control handlers for `bossctl` (`agents status` / `focus` /
//! `send` / `interrupt` / `stop` / `reap` / `retire-pane` /
//! `transcript` / `launch` / `list` / `pools`), the reference-resolution
//! helpers shared with `bossctl probe`, and the neighboring `work start`
//! / `work cancel` / `reveal` / `open` verbs.
//!
//! Grouped here so `lib.rs` stays focused on dispatch. Shared command
//! types and helpers come in through `use super::*`.

use super::*;

use boss_engine::work::dispatch_halt_headline;

/// `println!` into a `String`, so a report can be built and asserted on.
macro_rules! outln {
    ($out:expr, $($arg:tt)*) => {{
        use std::fmt::Write as _;
        let _ = writeln!($out, $($arg)*);
    }};
}

/// Render the structured deadline in this CLI process’s local timezone.
fn recovery_caption(state: &LiveWorkerState) -> Option<String> {
    let reason = state.recovery_status.as_ref()?;
    let Some(at) = state.recovery_resume_at else {
        return Some(reason.clone());
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    if at <= now {
        return Some(format!("{reason}; resuming now"));
    }
    let local = boss_engine_utils::format_local::format_local_ms(at.saturating_mul(1000));
    Some(format!("{reason}; resumes at {local}"))
}

fn local_wait_expiry(raw: Option<&str>, fallback: &str) -> String {
    raw.map(|raw| {
        boss_engine_utils::iso8601::parse_stored_timestamp(raw)
            .map(|at| boss_engine_utils::format_local::format_local_ms(at.saturating_mul(1000)))
            .unwrap_or_else(|| raw.to_owned())
    })
    .unwrap_or_else(|| fallback.to_owned())
}

/// Resolve a positional `agent` argument to a live worker entry.
///
/// Tries, in order: (a) exact match on `run_id`, (b) exact match on
/// numeric `slot_id`, (c) case-insensitive exact match on crew
/// `name`. The first non-empty tier wins; an ambiguous tier (more
/// than one match) errors with the candidate list.
///
/// Names resolve only over currently-live slots — historical run
/// ids stay run-id-only on purpose, so a typo'd crew name doesn't
/// silently match a closed run.
pub(crate) fn resolve_agent_ref<'a>(reference: &str, states: &'a [LiveWorkerState]) -> Result<&'a LiveWorkerState> {
    let by_run: Vec<&LiveWorkerState> = states.iter().filter(|s| s.run_id == reference).collect();
    if !by_run.is_empty() {
        return pick_unique(reference, by_run, states);
    }
    if let Ok(slot) = reference.parse::<u8>() {
        let by_slot: Vec<&LiveWorkerState> = states.iter().filter(|s| s.slot_id == slot).collect();
        if !by_slot.is_empty() {
            return pick_unique(reference, by_slot, states);
        }
    }
    let by_name: Vec<&LiveWorkerState> = states
        .iter()
        .filter(|s| s.name.eq_ignore_ascii_case(reference))
        .collect();
    if !by_name.is_empty() {
        return pick_unique(reference, by_name, states);
    }
    bail!(
        "no live worker matches `{reference}`. {}",
        live_candidates_summary(states),
    )
}

pub(crate) fn pick_unique<'a>(
    reference: &str,
    matches: Vec<&'a LiveWorkerState>,
    states: &'a [LiveWorkerState],
) -> Result<&'a LiveWorkerState> {
    if matches.len() == 1 {
        return Ok(matches[0]);
    }
    bail!(
        "`{reference}` matches multiple live workers: {}. {}",
        matches
            .iter()
            .map(|s| format!("slot {} ({}) run {}", s.slot_id, s.name, s.run_id))
            .collect::<Vec<_>>()
            .join(", "),
        live_candidates_summary(states),
    )
}

pub(crate) fn live_candidates_summary(states: &[LiveWorkerState]) -> String {
    if states.is_empty() {
        return "no live workers".into();
    }
    let mut sorted: Vec<&LiveWorkerState> = states.iter().collect();
    sorted.sort_by_key(|s| s.slot_id);
    let labels: Vec<String> = sorted
        .iter()
        .map(|s| format!("slot {} ({})", s.slot_id, s.name))
        .collect();
    format!("Live: {}", labels.join(", "))
}

/// True if `reference` looks like a name or numeric slot-shaped reference (so a
/// resolver miss should be terminal rather than falling back to a
/// historical run-id lookup). A run id like `exec_18ad...` falls
/// through both checks.
pub(crate) fn looks_like_name_or_slot(reference: &str) -> bool {
    if !reference.is_empty() && reference.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    let normalized = reference.to_ascii_lowercase();
    let persona = normalized.strip_suffix(" (remote)").unwrap_or(&normalized);
    ROSTER.iter().any(|name| name.eq_ignore_ascii_case(persona))
        || persona
            .strip_prefix("ensign ")
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Whether a worker-resolution miss may fall back to a friendly work-item
/// selector. Slot-shaped references and crew names must remain worker errors.
fn work_item_fallback_eligible(reference: &str) -> bool {
    !looks_like_name_or_slot(reference)
}

/// Resolve `reference` to a work item via the engine's shared id-resolution
/// choke point (`GetWorkItem` → `WorkDb::resolve_work_item_ref`).
///
/// Accepts typed friendly short ids, hash-prefixed or bare numeric ids,
/// `slug/n` product-scoped selectors, and primary `task_…` / `proj_…` / `prod_…` ids. Ambiguous
/// short ids hard-error with every candidate listed — never silently
/// pick the first product match.
///
/// Returns `Ok(None)` for anything that is not a work-item selector form
/// (run ids, slot numbers, crew names) so callers can fall through to
/// their own resolution. A friendly form that matches nothing also
/// returns `Ok(None)` (not an error) so agent verbs can report "no
/// worker matches" (with live / durable candidate lists) rather than
/// "no such work item". Ambiguity still hard-errors — it must never
/// fall through to the first-product-match path.
pub(crate) async fn resolve_work_item_ref(client: &mut BossClient, reference: &str) -> Result<Option<WorkItem>> {
    let looks_like_work_item =
        boss_protocol::is_friendly_work_item_selector(reference) || boss_protocol::is_typed_work_item_id(reference);
    if !looks_like_work_item {
        return Ok(None);
    }
    // Normalize bare/hash short ids to the T{n} wire form so GetWorkItem
    // hits the shared engine choke point uniformly.
    let wire_id = match boss_protocol::parse_work_item_selector(reference) {
        boss_protocol::WorkItemSelector::ShortId(n) => boss_protocol::short_id_wire_form(n),
        _ => reference.to_owned(),
    };
    match client
        .send_request(&FrontendRequest::GetWorkItem { id: wire_id })
        .await
        .context("resolving work item")?
    {
        FrontendEvent::WorkItemResult { item } => Ok(Some(item)),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            // Discriminate via protocol markers (not free-form English) so
            // a reworded engine message cannot silently flip this back to
            // "pick the first product". Ambiguity must surface; not-found
            // falls through to no_worker_matches_error.
            if message.contains(boss_protocol::WORK_ITEM_ID_AMBIGUOUS_MARKER) {
                bail!("{message}");
            }
            if message.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER) {
                return Ok(None);
            }
            // Unknown error class from the engine — surface it rather
            // than swallow.
            bail!("{message}");
        }
        _ => Ok(None),
    }
}

/// If `selector` looks like a typed friendly work-item id (a letter
/// prefix plus number, any case), resolve it to the primary id via the engine and search `states`
/// for a live worker running that work item. Returns the matching state,
/// or `None` when the selector isn't a friendly-id form or no live worker
/// is found for the resolved item.
async fn resolve_tnnn_to_live_worker<'a>(
    client: &mut BossClient,
    selector: &str,
    states: &'a [LiveWorkerState],
) -> Result<Option<&'a LiveWorkerState>> {
    let Some(item) = resolve_work_item_ref(client, selector).await? else {
        return Ok(None);
    };
    let primary_id = item.primary_id();
    Ok(states.iter().find(|s| s.work_item_id.as_deref() == Some(primary_id)))
}

/// Resolve `reference` to a live worker's run id.
///
/// Disambiguation order (first tier with any match wins; an ambiguous tier
/// still errors rather than falling through):
///
/// 1. Live registry: run id, then numeric slot id, then crew name (see
///    [`resolve_agent_ref`]).
/// 2. Engine's durable/hosted-pane roster, same run-id/slot-id/crew-name
///    order (a worker the live registry has dropped — crash, terminal-fail
///    path, spawn-ack timeout — but the app and durable state still
///    account for).
/// 3. Friendly work-item id (typed short id) — but only when `reference`
///    does not itself look like a slot id or a crew name. A bare decimal
///    integer or a roster name is far more likely to be a worker
///    reference than a work-item short id here, since every verb sharing
///    this resolver operates on workers and an operator reading a slot
///    number off `agents list` expects it to resolve as a slot, not get
///    reinterpreted as `T<n>` against an unrelated product. See
///    [`looks_like_name_or_slot`].
///
/// Errors with a combined candidate list (live AND durable-tracked-but-not-
/// live) when nothing matches at all.
///
/// Shared by every `agents` verb whose engine RPC takes a bare run id and
/// has no raw-passthrough escape hatch of its own (`stop`/`reap` layer
/// their own on top — see [`agents_stop`]/[`agents_reap`]).
async fn resolve_agent_ref_or_work_item(
    client: &mut BossClient,
    reference: &str,
    states: &[LiveWorkerState],
) -> Result<String> {
    if let Ok(state) = resolve_agent_ref(reference, states) {
        return Ok(state.run_id.clone());
    }
    let hosted = fetch_hosted_pane_statuses(client).await?;
    if let Some(pane) = resolve_hosted_pane_ref(reference, &hosted)? {
        return Ok(pane.run_id.clone());
    }
    if !work_item_fallback_eligible(reference) {
        return Err(no_worker_matches_error(reference, states, &hosted));
    }
    if let Some(state) = resolve_tnnn_to_live_worker(client, reference, states).await? {
        return Ok(state.run_id.clone());
    }
    Err(no_worker_matches_error(reference, states, &hosted))
}

pub(crate) async fn fetch_live_states(client: &mut BossClient) -> Result<Vec<LiveWorkerState>> {
    match client
        .send_request(&FrontendRequest::ListWorkerLiveStates)
        .await
        .context("sending ListWorkerLiveStates")?
    {
        FrontendEvent::WorkerLiveStatesList { states, .. } => Ok(states),
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected list: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// Fetch the on-demand tmux evidence paired with the live-state snapshot.
/// The engine deliberately avoids putting process probes in hook broadcasts.
pub(crate) async fn fetch_tmux_worker_statuses(client: &mut BossClient) -> Result<Vec<TmuxWorkerStatus>> {
    match client
        .send_request(&FrontendRequest::ListTmuxWorkerStatuses)
        .await
        .context("sending ListTmuxWorkerStatuses")?
    {
        FrontendEvent::TmuxWorkerStatusesList { statuses } => Ok(statuses),
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected tmux status list: {message}")
        }
        other => bail!("engine returned unexpected tmux status response: {other:?}"),
    }
}

/// Fetch every pane the app hosts, classified against the engine's live
/// registry and durable state (live / terminal-entry-with-live-process /
/// durable-occupant-no-registry / OccupancyInconclusive / husk) — see
/// [`HostedPaneState`]. This is the durable-state fallback
/// every `agents` verb consults once a plain live-registry lookup misses,
/// so a crew name or slot id shown in the app still
/// resolves after the engine drops the live registry entry.
pub(crate) async fn fetch_hosted_pane_statuses(client: &mut BossClient) -> Result<Vec<HostedPaneStatus>> {
    match client
        .send_request(&FrontendRequest::ListHostedPaneStatuses)
        .await
        .context("sending ListHostedPaneStatuses")?
    {
        FrontendEvent::HostedPaneStatusList { panes } => Ok(panes),
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected list: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// Resolve `reference` against the durable/hosted-pane roster: exact
/// `run_id`, then numeric `slot_id`, then case-insensitive `crew_name` —
/// the same tier order as [`resolve_agent_ref`]. Returns `Ok(None)` on a
/// total miss (callers chain further fallbacks), and errors only when
/// `reference` matches more than one pane in the same tier.
pub(crate) fn resolve_hosted_pane_ref<'a>(
    reference: &str,
    panes: &'a [HostedPaneStatus],
) -> Result<Option<&'a HostedPaneStatus>> {
    let by_run: Vec<&HostedPaneStatus> = panes.iter().filter(|p| p.run_id == reference).collect();
    if !by_run.is_empty() {
        return pick_unique_pane(reference, by_run).map(Some);
    }
    if let Ok(slot) = reference.parse::<u8>() {
        let by_slot: Vec<&HostedPaneStatus> = panes.iter().filter(|p| p.slot_id == slot).collect();
        if !by_slot.is_empty() {
            return pick_unique_pane(reference, by_slot).map(Some);
        }
    }
    let by_name: Vec<&HostedPaneStatus> = panes
        .iter()
        .filter(|p| p.crew_name.eq_ignore_ascii_case(reference))
        .collect();
    if !by_name.is_empty() {
        // A durable persona name outlives its release and can be reallocated,
        // so a lingering husk may share a name with a live pane. Prefer the
        // non-husk panes and report ambiguity only among same-liveness panes.
        let live: Vec<&HostedPaneStatus> = by_name
            .iter()
            .copied()
            .filter(|p| !matches!(p.state, HostedPaneState::Husk))
            .collect();
        let candidates = if live.is_empty() { by_name } else { live };
        return pick_unique_pane(reference, candidates).map(Some);
    }
    Ok(None)
}

fn pick_unique_pane<'a>(reference: &str, matches: Vec<&'a HostedPaneStatus>) -> Result<&'a HostedPaneStatus> {
    if matches.len() == 1 {
        return Ok(matches[0]);
    }
    bail!(
        "`{reference}` matches multiple tracked panes: {}",
        matches
            .iter()
            .map(|p| format!(
                "slot {} ({}) run {} [{}]",
                p.slot_id,
                p.crew_name,
                p.run_id,
                pane_state_label(&p.state)
            ))
            .collect::<Vec<_>>()
            .join(", "),
    )
}

fn pane_state_label(state: &HostedPaneState) -> &'static str {
    match state {
        HostedPaneState::Live => "live",
        HostedPaneState::LiveProcessNoRegistry { .. } => "terminal entry, live process",
        HostedPaneState::DurableOccupantNoRegistry { .. } => "durable occupant, no live-state",
        HostedPaneState::OccupancyInconclusive { .. } => "occupancy inconclusive",
        HostedPaneState::Husk => "husk",
    }
}

/// Build the "no worker matches" error for a reference that resolved in
/// neither the live registry nor the durable/hosted-pane roster, listing
/// both so the caller can see what was actually searched — not just the
/// live crew (mirrors what `live_candidates_summary` alone used to show).
fn no_worker_matches_error(reference: &str, states: &[LiveWorkerState], hosted: &[HostedPaneStatus]) -> anyhow::Error {
    let live = live_candidates_summary(states);
    let non_live: Vec<String> = hosted
        .iter()
        .filter(|p| !matches!(p.state, HostedPaneState::Live))
        .map(|p| {
            format!(
                "slot {} ({}) run {} [{}]",
                p.slot_id,
                p.crew_name,
                p.run_id,
                pane_state_label(&p.state)
            )
        })
        .collect();
    if non_live.is_empty() {
        anyhow::anyhow!("no worker matches `{reference}`. {live}")
    } else {
        anyhow::anyhow!(
            "no worker matches `{reference}`. {live}. Also tracked (not live): {}",
            non_live.join(", "),
        )
    }
}
/// Show live runtime status for the worker referenced by `agent`
/// (run id, slot id, or crew name). Falls back to the finalised
/// `WorkRun` record (the historical snapshot the engine persists
/// once the run row finalises) when the reference looks like a
/// run id and no matching live entry is found — so the verb still
/// works for runs that have already terminated. Crew-name and
/// slot-id references that miss are *not* fall through to the
/// historical lookup; they error with the live candidate list to
/// avoid silently matching a typo against a closed run.
pub(crate) async fn agents_status(socket_path: &Option<String>, json: bool, agent: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;

    if let Some(text) = status_report_for_reference(&mut client, json, &agent, &states).await? {
        print!("{text}");
        return Ok(());
    }

    // No live entry and the reference doesn't look like a name or
    // slot — assume it's a historical run id.
    let response = client
        .send_request(&FrontendRequest::GetRun { id: agent.clone() })
        .await
        .context("sending GetRun")?;
    let run = match response {
        FrontendEvent::RunResult { run } => run,
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected status: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    };

    // Prefer live worker state for activity. Keep the execution fallback for
    // legacy run rows closed at spawn and launches with lifetime tracking off.
    let live = states
        .iter()
        .find(|s| s.execution_id.as_deref() == Some(run.execution_id.as_str()) || s.run_id == run.execution_id);

    let execution = if live.is_some() {
        None
    } else {
        match client
            .send_request(&FrontendRequest::GetExecution {
                id: run.execution_id.clone(),
            })
            .await
            .context("sending GetExecution")?
        {
            FrontendEvent::ExecutionResult { execution } => Some(execution),
            _ => None,
        }
    };

    print_run_lifecycle(json, &run, live, execution.as_ref());
    Ok(())
}

/// Render the status of a live worker, a durably tracked hosted pane, or a
/// work item with no worker, each with the stored run and execution failure
/// text. `None` means the reference matches none of them, so the caller falls
/// back to a historical run lookup.
async fn status_report_for_reference(
    client: &mut BossClient,
    json: bool,
    agent: &str,
    states: &[LiveWorkerState],
) -> Result<Option<String>> {
    match resolve_agent_ref(agent, states) {
        Ok(state) => return Ok(Some(live_state_report(client, json, state).await)),
        Err(_) => {
            // Durable-state fallback: a crew name or slot id shown in the
            // app must resolve even after the engine has dropped
            // the live registry entry (crash, terminal-fail path, spawn-ack
            // timeout).
            let hosted = fetch_hosted_pane_statuses(client).await?;
            if let Some(pane) = resolve_hosted_pane_ref(agent, &hosted)? {
                let (run, execution) = fetch_pane_stored_records(client, &pane.run_id).await;
                return Ok(Some(hosted_pane_status_text(
                    json,
                    pane,
                    run.as_ref(),
                    execution.as_ref(),
                )));
            }
            if looks_like_name_or_slot(agent) {
                return Err(no_worker_matches_error(agent, states, &hosted));
            }
        }
    }

    // Not a live worker. If the reference resolves to a work item (a typed
    // short id or a primary task_/proj_/prod_ id), report on it directly. This
    // is the only path available for a work item the engine has *parked*
    // rather than dispatched — e.g. the orphan-sweep / pr_review-recovery
    // churn guard: there is no live worker and (if it never got far enough
    // to spawn one) no `work_runs` row either, so the `GetRun` fallback
    // would just error with "no such run".
    if let Some(work_item) = resolve_work_item_ref(client, agent).await? {
        let primary_id = work_item.primary_id().to_owned();
        if let Some(state) = states
            .iter()
            .find(|s| s.work_item_id.as_deref() == Some(primary_id.as_str()))
        {
            return Ok(Some(live_state_report(client, json, state).await));
        }
        return Ok(Some(parked_work_item_status(client, json, &work_item).await?));
    }
    Ok(None)
}

/// A live worker's report with the stored errors of its latest run and
/// execution. The registry entry can outlive a failed start, and the failure
/// text is recorded only on those rows.
async fn live_state_report(client: &mut BossClient, json: bool, state: &LiveWorkerState) -> String {
    let execution_id = state.execution_id.as_deref().unwrap_or(&state.run_id);
    let (run, execution) = fetch_pane_stored_records(client, execution_id).await;
    live_state_text(json, state, run.as_ref(), execution.as_ref())
}

/// Report on a work item that resolved from `bossctl agents status`'s
/// argument but has no live worker backing it — the case a bare `GetRun`
/// lookup can't handle because the item may never have gotten far enough
/// to spawn one (e.g. parked by the orphan-sweep / pr_review-recovery churn
/// guard). Prints the item's own status plus its current execution
/// (`GetTaskRuntime`) and any open operational attention items
/// (`ListAttentionItemsForWorkItem`).
///
/// Two representations carry the "why is this active/todo with no worker"
/// signal, and this prints both: a `churn_guard_parked` open attention item
/// (still how `pr_review_recovery` files it) via `open_attention_items`
/// below, and `tasks.dispatch_failed_reason` / `dispatch_failed_error` (how
/// `orphan_sweep`'s churn guard and a pre-spawn dispatch failure park a
/// `Task`/`Chore` since `docs/designs/dispatch-halt-state-vs-attention-items.md`)
/// printed alongside `status`, mirroring `print_task_details` in
/// `cli/src/output.rs`. Without the latter, a churn-parked task/chore would
/// print `status: todo` followed by "(no open attention items)" with no clue
/// why — the same read-surface gap `boss task/chore show` already closed.
async fn parked_work_item_status(client: &mut BossClient, json: bool, work_item: &WorkItem) -> Result<String> {
    let mut out = String::new();
    let primary_id = work_item.primary_id().to_owned();

    let runtime = match client
        .send_request(&FrontendRequest::GetTaskRuntime {
            work_item_id: primary_id.clone(),
        })
        .await
        .context("sending GetTaskRuntime")?
    {
        FrontendEvent::TaskRuntimeResult { runtime } => Some(runtime),
        _ => None,
    };
    let execution = match runtime.as_ref().and_then(|runtime| runtime.execution_id.clone()) {
        Some(id) => match client
            .send_request(&FrontendRequest::GetExecution { id })
            .await
            .context("sending GetExecution")?
        {
            FrontendEvent::ExecutionResult { execution } => Some(execution),
            _ => None,
        },
        None => None,
    };
    let latest_run = match execution.as_ref() {
        Some(execution) => fetch_latest_run(client, &execution.id).await,
        None => None,
    };
    let attention_items = match client
        .send_request(&FrontendRequest::ListAttentionItemsForWorkItem {
            work_item_id: primary_id.clone(),
        })
        .await
        .context("sending ListAttentionItemsForWorkItem")?
    {
        FrontendEvent::AttentionItemsForWorkItemList { items, .. } => items,
        _ => Vec::new(),
    };
    let open_attention_items: Vec<_> = attention_items
        .into_iter()
        .filter(|item| item.status == "open")
        .collect();

    if json {
        outln!(
            out,
            "{}",
            serde_json::json!({
                "work_item": work_item,
                "live_worker_state": serde_json::Value::Null,
                "task_runtime": runtime,
                "execution": execution,
                "errors": stored_errors_json(latest_run.as_ref(), execution.as_ref()),
                "open_attention_items": open_attention_items,
            })
        );
        return Ok(out);
    }

    let (status, name) = match work_item {
        WorkItem::Task(t) | WorkItem::Chore(t) => (t.status.as_str().to_owned(), t.name.as_str()),
        WorkItem::Project(p) => (p.status.as_str().to_owned(), p.name.as_str()),
        WorkItem::Product(p) => (p.status.clone(), p.name.as_str()),
    };
    outln!(out, "{primary_id} \"{name}\" — no live worker");
    outln!(out, "  status: {status}");
    if let WorkItem::Task(t) | WorkItem::Chore(t) = work_item
        && let Some(reason) = t.dispatch_failed_reason.as_deref()
    {
        outln!(out, "  {}", dispatch_halt_headline(reason));
        if let Some(error) = t.dispatch_failed_error.as_deref() {
            outln!(out, "    {error}");
        }
    }
    if let Some(runtime) = &runtime {
        outln!(
            out,
            "  current_execution: {} [{}]",
            runtime.execution_id.as_deref().unwrap_or("-"),
            runtime
                .execution_status
                .as_ref()
                .map(|s| s.to_string())
                .unwrap_or_else(|| "-".to_owned())
        );
    }
    for line in stored_error_lines(latest_run.as_ref(), execution.as_ref()) {
        outln!(out, "{line}");
    }
    if open_attention_items.is_empty() {
        outln!(out, "  (no open attention items)");
    } else {
        outln!(out, "  open attention items:");
        for item in &open_attention_items {
            outln!(out, "    [{}] {} (since {})", item.kind, item.title, item.created_at);
        }
    }
    Ok(out)
}

/// The most recent run of an execution; best-effort, so a missing run never
/// fails a status read.
async fn fetch_latest_run(client: &mut BossClient, execution_id: &str) -> Option<WorkRun> {
    match client
        .send_request(&FrontendRequest::ListRuns {
            execution_id: execution_id.to_owned(),
        })
        .await
    {
        Ok(FrontendEvent::RunsList { runs, .. }) => runs.into_iter().max_by(|a, b| a.created_at.cmp(&b.created_at)),
        _ => None,
    }
}

/// The stored latest run and execution behind a hosted pane; its `run_id` is
/// the execution id. Best-effort, like [`fetch_latest_run`].
async fn fetch_pane_stored_records(
    client: &mut BossClient,
    execution_id: &str,
) -> (Option<WorkRun>, Option<WorkExecution>) {
    let request = FrontendRequest::GetExecution {
        id: execution_id.to_owned(),
    };
    let execution = match client.send_request(&request).await {
        Ok(FrontendEvent::ExecutionResult { execution }) => Some(execution),
        _ => None,
    };
    (fetch_latest_run(client, execution_id).await, execution)
}

/// Failure text stored for a run (`work_runs.error_text`) and its execution
/// (`work_executions.last_error`). A pre-start failure is recorded only here,
/// so it may be present even when no worker process ever started.
fn stored_errors_json(run: Option<&WorkRun>, execution: Option<&WorkExecution>) -> serde_json::Value {
    serde_json::json!({
        "run_error_text": run.and_then(|run| run.error_text.as_deref()),
        "execution_last_error": execution.and_then(|execution| execution.last_error.as_deref()),
    })
}

/// Text-mode lines for the stored failure text; empty when neither is set.
fn stored_error_lines(run: Option<&WorkRun>, execution: Option<&WorkExecution>) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(error) = run.and_then(|run| run.error_text.as_deref()).filter(|e| !e.is_empty()) {
        lines.push(format!("  run error:     {error}"));
    }
    if let Some(error) = execution
        .and_then(|execution| execution.last_error.as_deref())
        .filter(|e| !e.is_empty())
    {
        lines.push(format!("  last error:    {error}"));
    }
    lines
}

/// Render the stored run alongside live activity or the owning execution.
/// The execution fallback also supports legacy runs closed at pane spawn.
fn print_run_lifecycle(json: bool, run: &WorkRun, live: Option<&LiveWorkerState>, execution: Option<&WorkExecution>) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "pane_spawn_run": run,
                "note": "pane_spawn_run is the worker run record (the key is retained for compatibility). Legacy runs may have closed at spawn. Live activity is in live_worker_state.",
                "live_worker_state": live,
                "execution": execution,
                "errors": stored_errors_json(Some(run), execution),
            })
        );
        return;
    }

    println!("run {}", run.id);
    println!("  execution:     {}", run.execution_id);
    println!("  run status:    {}", run.status);
    if let Some(s) = &run.started_at {
        println!("  run started:   {s}");
    }
    if let Some(f) = &run.finished_at {
        println!("  run finished:  {f}");
    }
    for line in stored_error_lines(Some(run), None) {
        println!("{line}");
    }

    match live {
        Some(state) => {
            println!();
            println!("worker is live — actual state:");
            print_live_state(false, state);
        }
        None => match execution {
            Some(exec) => {
                println!();
                println!("worker lifecycle (execution {}):", exec.id);
                println!("  status:   {}", exec.status.as_str());
                if let Some(s) = &exec.started_at {
                    println!("  started:  {s}");
                }
                if let Some(f) = &exec.finished_at {
                    println!("  finished: {f}");
                }
                for line in experiments::status_lines(&exec.experiments) {
                    println!("{line}");
                }
                for line in stored_error_lines(None, Some(exec)) {
                    println!("{line}");
                }
            }
            None => {
                println!(
                    "  (could not resolve owning execution {} for worker lifecycle)",
                    run.execution_id
                );
            }
        },
    }
}

/// List every live worker slot (model, activity, current tool, last
/// event time). Unlike the previous `agents list`, this is sourced
/// from the engine's in-memory LiveWorkerState rather than from the
/// finalised WorkRun records — those finalise within ~1s of spawn
/// and don't reflect the live worker.
pub(crate) async fn agents_list_live(socket_path: &Option<String>, json: bool, all: bool) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let (tmux_statuses, tmux_fetch_failed) = match fetch_tmux_worker_statuses(&mut client).await {
        Ok(statuses) => (statuses, false),
        Err(err) => {
            eprintln!("warning: tmux worker statuses unavailable ({err}); listing workers without tmux evidence");
            (Vec::new(), true)
        }
    };
    let tmux_status_by_execution: HashMap<&str, &TmuxWorkerStatus> = tmux_statuses
        .iter()
        .map(|status| (status.execution_id.as_str(), status))
        .collect();

    let hosted = if all {
        fetch_hosted_pane_statuses(&mut client).await?
    } else {
        Vec::new()
    };

    if json {
        println!(
            "{}",
            serde_json::json!({
                "live_worker_states": states,
                "tmux_worker_statuses": tmux_statuses,
                "hosted_pane_statuses": hosted,
            })
        );
        return Ok(());
    }

    if states.is_empty() {
        println!("no active workers");
    } else {
        for state in &states {
            let evidence = if tmux_fetch_failed {
                TmuxListEvidence::FetchFailed
            } else {
                match tmux_status_by_execution.get(state.run_id.as_str()) {
                    Some(status) => TmuxListEvidence::Present(status),
                    None => TmuxListEvidence::Missing,
                }
            };
            print_live_state_short(state, evidence);
        }
    }
    if all {
        // Panes already shown above via `states` are `Live`-classified here
        // too — only render the ones the primary live list can't show:
        // a worker the engine lost live-track of but durable state still
        // corroborates (`LiveProcessNoRegistry` / `DurableOccupantNoRegistry`),
        // and true husks.
        let additional: Vec<&HostedPaneStatus> = hosted
            .iter()
            .filter(|p| !matches!(p.state, HostedPaneState::Live))
            .collect();
        if additional.is_empty() {
            println!("no additional hosted panes (no terminal-entry-with-live-process panes or husks)");
        } else {
            for pane in &additional {
                match &pane.state {
                    HostedPaneState::LiveProcessNoRegistry { evidence } => println!(
                        "slot {}  {}  run={}  TERMINAL ENTRY, LIVE PROCESS ({evidence}) — \
                         `bossctl agents stop {}` or `bossctl agents retire-pane {}` to reap it",
                        pane.slot_id, pane.crew_name, pane.run_id, pane.run_id, pane.slot_id,
                    ),
                    HostedPaneState::DurableOccupantNoRegistry { status } => {
                        println!("{}", durable_occupant_list_line(pane, status))
                    }
                    HostedPaneState::OccupancyInconclusive { evidence } => println!(
                        "slot {}  {}  run={}  OCCUPANCY INCONCLUSIVE ({evidence}) — \
                         resolve the probe failure, or run `bossctl agents stop {}` then `bossctl agents retire-pane {}`",
                        pane.slot_id, pane.crew_name, pane.run_id, pane.run_id, pane.slot_id,
                    ),
                    HostedPaneState::Husk => println!(
                        "slot {}  {}  run={}  HUSK (app viewer only, no engine-tracked run, no live process — \
                         retire with `bossctl agents retire-pane {}`)",
                        pane.slot_id, pane.crew_name, pane.run_id, pane.slot_id,
                    ),
                    HostedPaneState::Live => unreachable!("filtered out above"),
                }
            }
        }
    }
    Ok(())
}

/// Print the exact, non-creating tmux attach command for one live worker.
/// Resolution deliberately shares the normal live-worker lookup tiers, then
/// requires a currently token-matched session before printing anything.
pub(crate) async fn agents_attach(socket_path: &Option<String>, json: bool, agent: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let run_id = resolve_agent_ref(&agent, &states)?.run_id.clone();
    let statuses = fetch_tmux_worker_statuses(&mut client).await?;
    let status = statuses
        .iter()
        .find(|status| status.execution_id == run_id)
        .ok_or_else(|| anyhow::anyhow!("engine returned no tmux status for live worker {run_id}"))?;
    let attach = attach_command_from_status(&run_id, status)?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "execution_id": run_id,
                "session_name": attach.session_name,
                "command": attach.command,
            })
        );
    } else {
        println!("{}", attach.command);
    }
    Ok(())
}

/// Decide whether a status row is safe to attach to, and take the
/// engine-authored command rather than reconstructing one client-side.
fn attach_command_from_status(run_id: &str, status: &TmuxWorkerStatus) -> Result<AttachTarget> {
    if status.adoption_state != TmuxAdoptionState::Adopted {
        bail!(
            "worker {run_id} is not attachable: tmux adoption_state={}",
            tmux_adoption_state_label(status.adoption_state)
        );
    }
    let session_name = status
        .session_name
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("worker {run_id} is adopted but has no tmux session name"))?
        .to_owned();
    let command = status
        .attach_command
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("worker {run_id} is adopted but has no attach command"))?
        .to_owned();
    Ok(AttachTarget { session_name, command })
}

#[derive(Debug)]
struct AttachTarget {
    session_name: String,
    command: String,
}

/// Resolve `agent` (run id, slot id, or crew name) to the slot to retire.
/// A bare numeric reference is always accepted directly as a slot id with
/// no lookup — retire-pane's break-glass contract has never required the
/// slot to be resolvable client-side (the engine handles an unknown or
/// never-allocated slot idempotently), and preserving that means a slot
/// invisible to both the live registry and the hosted-pane roster (e.g.
/// the app itself is unreachable) can still be targeted by number. A crew
/// name or run id, which are never bare numbers, always goes through
/// resolution against the live registry and then the durable/hosted-pane
/// roster — the fix this verb exists for.
async fn resolve_retire_pane_slot(client: &mut BossClient, agent: &str) -> Result<u8> {
    if let Ok(slot) = agent.parse::<u8>() {
        return Ok(slot);
    }
    let states = fetch_live_states(client).await?;
    if let Ok(state) = resolve_agent_ref(agent, &states) {
        return Ok(state.slot_id);
    }
    let hosted = fetch_hosted_pane_statuses(client).await?;
    if let Some(pane) = resolve_hosted_pane_ref(agent, &hosted)? {
        return Ok(pane.slot_id);
    }
    Err(no_worker_matches_error(agent, &states, &hosted))
}

pub(crate) async fn agents_retire_pane(socket_path: &Option<String>, json: bool, agent: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let slot_id = resolve_retire_pane_slot(&mut client, &agent).await?;
    let response = client
        .send_request(&FrontendRequest::RetirePane { slot_id })
        .await
        .context("sending RetirePane")?;
    match response {
        FrontendEvent::PaneRetired { slot_id } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "retired",
                        "slot_id": slot_id,
                    })
                );
            } else {
                println!("retired pane in slot {slot_id}");
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected retire-pane: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// True when `reference` has the shape of an execution id (`exec_…`).
///
/// Used by `agents stop`/`agents reap` to decide whether a resolver miss
/// should still be forwarded to the engine raw — see [`agents_stop`] for
/// why. Deliberately narrow: a crew name or slot number that misses must
/// still fail loudly with the candidate list rather than being posted to
/// the engine as a run id.
fn looks_like_execution_id(reference: &str) -> bool {
    reference.starts_with("exec_")
}

/// Stop the worker referenced by `agent`.
///
/// Resolution goes through the live-worker list, then the engine's
/// durable/hosted-pane roster (`resolve_agent_ref_or_work_item`) — which
/// covers a worker the engine has LOST TRACK of. That is not a
/// hypothetical: a run whose execution was wrongly terminalized has its
/// `LiveWorkerState` cleared while its process keeps running, so on
/// 2026-07-28 `bossctl agents stop <exec-id>` answered `no live worker
/// matches` for all six stranded workers and an operator had to `kill`
/// them by pid. Being unable to reap a running worker is its own defect,
/// independent of how it got stranded.
///
/// As a last resort, an `exec_…` reference that misses BOTH the live list
/// and the durable/hosted-pane roster (a pane already torn down
/// everywhere but the DB row) is forwarded to the engine raw. The
/// engine's stop path resolves the worker from durable state
/// (`work_runs.shell_pid`) and reaps the tmux worker and its OS process
/// tree, detaching any app viewer. Other reference forms (crew name, slot id) still fail
/// with the candidate list — a typo'd name must not be posted to the
/// engine as a run id.
pub(crate) async fn agents_stop(socket_path: &Option<String>, json: bool, agent: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let run_id = match resolve_agent_ref_or_work_item(&mut client, &agent, &states).await {
        Ok(run_id) => run_id,
        Err(_) if looks_like_execution_id(&agent) => {
            eprintln!(
                "warning: {agent} is not tracked live or in durable pane state; forwarding it to the \
                 engine as a raw run id anyway (this is the shape a pane torn down everywhere but its \
                 own DB row takes)"
            );
            agent.clone()
        }
        Err(err) => return Err(err),
    };
    let response = client
        .send_request(&FrontendRequest::StopRun { run_id: run_id.clone() })
        .await
        .context("sending StopRun")?;
    match response {
        FrontendEvent::RunStopped { run_id: returned } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "stopped",
                        "run_id": returned,
                    })
                );
            } else {
                println!("stopped run {returned}");
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected stop: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// Place an explicit hold on the worker referenced by `agent`, exempting
/// it from the idle-park and auto-reap sweeps until released (`agents
/// release-hold`) or the run ends.
pub(crate) async fn agents_hold(
    socket_path: &Option<String>,
    json: bool,
    agent: String,
    reason: Option<String>,
) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let run_id = resolve_agent_ref_or_work_item(&mut client, &agent, &states).await?;
    let response = client
        .send_request(&FrontendRequest::HoldRun {
            run_id: run_id.clone(),
            reason,
        })
        .await
        .context("sending HoldRun")?;
    match response {
        FrontendEvent::RunHeld {
            run_id: returned,
            reason,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "held",
                        "run_id": returned,
                        "reason": reason,
                    })
                );
            } else {
                match reason {
                    Some(reason) => println!("held run {returned} ({reason})"),
                    None => println!("held run {returned}"),
                }
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected hold: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// Release a hold previously placed by `agents hold` on the worker
/// referenced by `agent`.
pub(crate) async fn agents_release_hold(socket_path: &Option<String>, json: bool, agent: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let run_id = resolve_agent_ref_or_work_item(&mut client, &agent, &states).await?;
    let response = client
        .send_request(&FrontendRequest::ReleaseHoldRun { run_id: run_id.clone() })
        .await
        .context("sending ReleaseHoldRun")?;
    match response {
        FrontendEvent::RunHoldReleased { run_id: returned } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "hold_released",
                        "run_id": returned,
                    })
                );
            } else {
                println!("released hold on run {returned}");
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected release-hold: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

pub(crate) async fn agents_focus(socket_path: &Option<String>, json: bool, agent: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let run_id = resolve_agent_ref_or_work_item(&mut client, &agent, &states).await?;
    let response = client
        .send_request(&FrontendRequest::FocusWorkerPane { run_id: run_id.clone() })
        .await
        .context("sending FocusWorkerPane")?;
    match response {
        FrontendEvent::WorkerPaneFocused {
            run_id: returned,
            slot_id,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "focused",
                        "run_id": returned,
                        "slot_id": slot_id,
                    })
                );
            } else {
                println!("focused slot {slot_id} (run {returned})");
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected focus: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

pub(crate) async fn reveal_work_item(socket_path: &Option<String>, json: bool, id: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&FrontendRequest::RevealWorkItem { id: id.clone() })
        .await
        .context("sending RevealWorkItem")?;
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    handle_reveal_response(response, json, &mut stdout, &mut stderr)
}

fn handle_reveal_response(
    response: FrontendEvent,
    json: bool,
    out: &mut impl std::io::Write,
    err: &mut impl std::io::Write,
) -> Result<()> {
    match response {
        FrontendEvent::WorkItemRevealed { id: canonical_id } => {
            if json {
                writeln!(
                    out,
                    "{}",
                    serde_json::json!({
                        "status": "revealed",
                        "id": canonical_id,
                    })
                )?;
            } else {
                writeln!(out, "revealed {canonical_id}")?;
            }
            Ok(())
        }
        FrontendEvent::WorkItemRevealAmbiguous {
            selector,
            message,
            candidates,
        } => {
            if json {
                writeln!(
                    out,
                    "{}",
                    serde_json::json!({
                        "status": "ambiguous",
                        "selector": selector,
                        "message": message,
                        "candidates": candidates,
                    })
                )?;
            } else {
                let short_id = boss_protocol::parse_short_id_number(&selector);
                writeln!(err, "{message}")?;
                for c in &candidates {
                    if let (Some(n), false) = (short_id, c.product_slug.is_empty()) {
                        writeln!(
                            err,
                            "  - {} ({}/{n})  {} — {} [{}]",
                            c.id, c.product_slug, c.product_name, c.name, c.status
                        )?;
                    } else {
                        writeln!(err, "  - {}  {} — {} [{}]", c.id, c.product_name, c.name, c.status)?;
                    }
                }
            }
            bail!("ambiguous selector {selector}; pass one of the ids above")
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected reveal: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// Open a markdown file in the Boss UI (the coordinator-invocable
/// equivalent of File ▸ Open). `path` is resolved against this
/// process's current directory before it goes on the wire — the
/// engine and the app each have their own working directory, so a
/// relative path is only unambiguous here, at the caller. Path
/// existence/readability/markdown-ness is validated engine-side (see
/// [`FrontendRequest::OpenDocument`]); this function's own error
/// handling only covers `std::env::current_dir` failing and the
/// engine's rejection responses (not found, not markdown, no app
/// session registered — the last one arrives with an actionable
/// "launch/relaunch Boss" message baked in by the engine).
/// Resolve `path` against `cwd` if it isn't already absolute. Split out
/// of [`open_document`] so the relative-path case can be tested
/// headlessly, without a socket connection.
pub(crate) fn resolve_document_path(cwd: &Path, path: &str) -> String {
    if Path::new(path).is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path).to_string_lossy().into_owned()
    }
}

pub(crate) async fn open_document(socket_path: &Option<String>, json: bool, path: String) -> Result<()> {
    let cwd = std::env::current_dir().context("resolving current directory for a relative path")?;
    let resolved = resolve_document_path(&cwd, &path);
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&FrontendRequest::OpenDocument { path: resolved.clone() })
        .await
        .context("sending OpenDocument")?;
    match response {
        FrontendEvent::DocumentOpened { path } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "opened",
                        "path": path,
                    })
                );
            } else {
                println!("opened {path}");
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected open: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// Send a nudge through the engine's pane delivery path. Busy interactive
/// workers are interrupted before submission; parked workers receive the
/// text directly. The engine owns the submit keystroke.
pub(crate) async fn agents_send(socket_path: &Option<String>, json: bool, agent: String, text: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let run_id = resolve_agent_ref_or_work_item(&mut client, &agent, &states).await?;
    let response = client
        .send_request(&FrontendRequest::SendInputToWorker {
            run_id: run_id.clone(),
            text,
        })
        .await
        .context("sending SendInputToWorker")?;
    match response {
        FrontendEvent::WorkerInputSent {
            run_id: returned,
            slot_id,
            probe_id,
        } => {
            if json {
                println!("{}", worker_input_sent_json(&returned, slot_id, probe_id.as_deref()));
            } else {
                for line in worker_input_sent_lines(&returned, slot_id, probe_id.as_deref()) {
                    println!("{line}");
                }
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected send: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// `--json` body of a successful `agents send`. `probe_id` is the receipt for
/// a busy-worker (interrupting) send and `null` otherwise.
fn worker_input_sent_json(run_id: &str, slot_id: u8, probe_id: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "status": "sent",
        "run_id": run_id,
        "slot_id": slot_id,
        "probe_id": probe_id,
    })
}

/// Human output of a successful `agents send`, one entry per line.
fn worker_input_sent_lines(run_id: &str, slot_id: u8, probe_id: Option<&str>) -> Vec<String> {
    let mut lines = vec![format!("sent input to slot {slot_id} (run {run_id})")];
    if let Some(probe_id) = probe_id {
        lines.push(format!("check delivery with: bossctl probe-status {probe_id}"));
    }
    lines
}

/// Interrupt the worker referenced by `agent` — equivalent to the
/// human pressing Esc inside that worker's pane. Cancels the
/// in-flight turn without killing the run.
pub(crate) async fn agents_interrupt(socket_path: &Option<String>, json: bool, agent: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let run_id = resolve_agent_ref_or_work_item(&mut client, &agent, &states).await?;
    let response = client
        .send_request(&FrontendRequest::InterruptWorkerPane { run_id: run_id.clone() })
        .await
        .context("sending InterruptWorkerPane")?;
    match response {
        FrontendEvent::WorkerPaneInterrupted {
            run_id: returned,
            slot_id,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "interrupted",
                        "run_id": returned,
                        "slot_id": slot_id,
                    })
                );
            } else {
                println!("interrupted slot {slot_id} (run {returned})");
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected interrupt: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// Retry capacity refusals until the deadline. The interval doubles after
/// each refusal up to `max_interval`, and the waiting notice is printed once.
/// When the deadline passes, the last refusal is returned as a timeout error.
async fn launch_with_retry<F, Fut, N>(
    mut send: F,
    wait: bool,
    deadline: Option<tokio::time::Instant>,
    interval: std::time::Duration,
    max_interval: std::time::Duration,
    mut notice: N,
) -> Result<FrontendEvent>
where
    F: FnMut() -> Fut,
    N: FnMut(&str),
    Fut: std::future::Future<Output = Result<FrontendEvent>>,
{
    let mut last: Option<String> = None;
    let mut doublings: u32 = 0;
    let started = tokio::time::Instant::now();
    loop {
        // Never cancel an in-flight mutation: its result may already have
        // committed. The deadline gates submission of every new request.
        if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            let Some(message) = last else {
                bail!("timed out before requesting execution");
            };
            bail!(
                "timed out after {}s waiting for a worker slot: {message}",
                started.elapsed().as_secs()
            );
        }
        let response = send().await?;
        let at_cap = matches!(
            &response,
            FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message }
                if boss_protocol::is_pool_hard_cap_refusal(message)
        );
        if !wait || !at_cap {
            return Ok(response);
        }
        if last.is_none() {
            notice("waiting for a worker slot (pool at hard cap)");
        }
        if let FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } = response {
            last = Some(message);
        }
        let delay = boss_backoff::exponential_delay(interval, max_interval, doublings);
        let wake = tokio::time::Instant::now() + delay;
        tokio::time::sleep_until(deadline.map_or(wake, |d| d.min(wake))).await;
        doublings = doublings.saturating_add(1);
    }
}

/// Explicit launch: use bounded main-pool overflow unless the caller opts to
/// wait for a regular slot. Other pools retain their existing hard caps.
pub(crate) async fn agents_launch(
    socket_path: &Option<String>,
    json: bool,
    work_item_id: String,
    preferred_workspace_id: Option<String>,
    host: Option<String>,
    // `Some(timeout)` = `--wait-for-slot` (inner `None` = no timeout):
    // retry while the engine refuses at the pool's hard cap.
    wait_for_slot: Option<Option<std::time::Duration>>,
) -> Result<()> {
    let deadline = wait_for_slot.flatten().map(|t| tokio::time::Instant::now() + t);
    let client = match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, connect(socket_path))
            .await
            .context("timed out connecting before requesting execution")??,
        None => connect(socket_path).await?,
    };
    let client = tokio::sync::Mutex::new(client);
    let request = FrontendRequest::RequestExecution {
        input: RequestExecutionInput::builder()
            .work_item_id(work_item_id)
            .maybe_preferred_workspace_id(preferred_workspace_id)
            .maybe_requested_host_id(host)
            .force(true)
            .allow_overflow(wait_for_slot.is_none())
            .build(),
    };
    let response = launch_with_retry(
        || async {
            client
                .lock()
                .await
                .send_request(&request)
                .await
                .context("sending RequestExecution (force)")
        },
        wait_for_slot.is_some(),
        deadline,
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(60),
        |message| eprintln!("{message}"),
    )
    .await?;
    match response {
        FrontendEvent::ExecutionRequested { execution }
        | FrontendEvent::ExecutionCreated { execution }
        | FrontendEvent::ExecutionResult { execution } => {
            print_execution(json, &execution);
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected agents launch: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

pub(crate) async fn work_start(
    socket_path: &Option<String>,
    json: bool,
    work_item_id: String,
    priority: Option<i64>,
    preferred_workspace_id: Option<String>,
    host: Option<String>,
    force: bool,
) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let input = RequestExecutionInput::builder()
        .work_item_id(work_item_id.clone())
        .maybe_priority(priority)
        .maybe_preferred_workspace_id(preferred_workspace_id)
        .maybe_requested_host_id(host)
        .bypass_dispatch_pause(force)
        .maybe_entry_point(force.then_some(DispatchAdmissionEntryPoint::Cli))
        .build();
    let response = client
        .send_request(&FrontendRequest::RequestExecution { input })
        .await
        .context("sending RequestExecution")?;
    match response {
        FrontendEvent::ExecutionRequested { execution }
        | FrontendEvent::ExecutionCreated { execution }
        | FrontendEvent::ExecutionResult { execution } => {
            print_execution(json, &execution);
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            // Surface the engine's refusal reason in both human (stderr,
            // via `main`'s `bail!` propagation) and `--json` output — a
            // forced refusal names the specific non-overridable blocker
            // (interactive cap, unmet dependency, ineligible status, or a
            // non-overridable breaker pause) rather than silently no-op'ing.
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "refused",
                        "work_item_id": work_item_id,
                        "forced": force,
                        "reason": message,
                    })
                );
            }
            bail!("engine rejected work start: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

pub(crate) async fn work_cancel(socket_path: &Option<String>, json: bool, execution_id: String) -> Result<()> {
    // Broad cancel: any non-terminal row (including running). For
    // never-started rows only, prefer `executions_cancel` /
    // `bossctl executions cancel`, which refuses live workers and
    // records an operator reason.
    cancel_execution_rpc(
        socket_path,
        json,
        execution_id,
        /* reason */ None,
        /* queued_only */ false,
        "work cancel",
    )
    .await
}

/// `bossctl executions cancel` — cancel never-started (`queued` /
/// `ready` / `waiting_dependency`) executions only. Refuses live /
/// mid-flight rows so operators don't confuse this with `agents stop`.
///
/// `execution_id` and `work_item_id` are mutually exclusive selectors:
/// by work item cancels every never-started execution currently on that
/// row (the usual "this item's queued work is moot" operator path).
pub(crate) async fn executions_cancel(
    socket_path: &Option<String>,
    json: bool,
    execution_id: Option<String>,
    work_item_id: Option<String>,
    reason: Option<String>,
) -> Result<()> {
    match (execution_id, work_item_id) {
        (Some(execution_id), None) => {
            cancel_execution_rpc(
                socket_path,
                json,
                execution_id,
                reason,
                /* queued_only */ true,
                "executions cancel",
            )
            .await
        }
        (None, Some(work_item_id)) => executions_cancel_for_work_item(socket_path, json, work_item_id, reason).await,
        (Some(_), Some(_)) => {
            bail!("pass either an execution id or --work-item, not both")
        }
        (None, None) => {
            bail!("pass an execution id or --work-item <id>")
        }
    }
}

async fn executions_cancel_for_work_item(
    socket_path: &Option<String>,
    json: bool,
    work_item_id: String,
    reason: Option<String>,
) -> Result<()> {
    let mut client = connect(socket_path).await?;
    // Resolve typed friendly short ids to the canonical task id —
    // `ListExecutions` filters on the primary key and does not do this
    // itself. Mirrors `GetWorkItem`'s resolving contract.
    let resolved_work_item_id = {
        let response = client
            .send_request(&FrontendRequest::GetWorkItem {
                id: work_item_id.clone(),
            })
            .await
            .context("sending GetWorkItem")?;
        match response {
            FrontendEvent::WorkItemResult { item } => item.primary_id().to_owned(),
            FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
                bail!("engine rejected work-item lookup for {work_item_id}: {message}")
            }
            other => bail!("engine returned unexpected response: {other:?}"),
        }
    };
    let response = client
        .send_request(&FrontendRequest::ListExecutions {
            work_item_id: Some(resolved_work_item_id.clone()),
            include_revision_chain: false,
        })
        .await
        .context("sending ListExecutions")?;
    let executions = match response {
        FrontendEvent::ExecutionsList { executions, .. } => executions,
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected list executions: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    };
    // Prefer the operator-supplied label in user-facing output, but use
    // the resolved id for RPC filters above.
    let work_item_id = resolved_work_item_id;
    // Never-started only — same gate the engine enforces under
    // `queued_only` (`ExecutionStatus::is_pre_run`). Filter client-side
    // so we don't spam WorkErrors for every historical terminal/running
    // row on the item. `claimed` is included: the spawn window has no
    // run yet, matching the engine's queued_only gate.
    let candidates: Vec<_> = executions.into_iter().filter(|e| e.status.is_pre_run()).collect();
    if candidates.is_empty() {
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "work_item_id": work_item_id,
                    "cancelled": [],
                    "count": 0,
                })
            );
        } else {
            println!("no never-started (queued/ready/waiting_dependency/claimed) executions for {work_item_id}");
        }
        return Ok(());
    }

    let mut cancelled = Vec::new();
    for exec in candidates {
        let response = client
            .send_request(&FrontendRequest::CancelExecution {
                execution_id: exec.id.clone(),
                reason: reason.clone(),
                queued_only: true,
            })
            .await
            .with_context(|| format!("sending CancelExecution for {}", exec.id))?;
        match response {
            FrontendEvent::ExecutionCancelled { execution } => {
                cancelled.push(execution);
            }
            FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
                bail!("engine rejected executions cancel for {}: {message}", exec.id)
            }
            other => bail!("engine returned unexpected response: {other:?}"),
        }
    }

    if json {
        println!(
            "{}",
            serde_json::json!({
                "work_item_id": work_item_id,
                "cancelled": cancelled,
                "count": cancelled.len(),
            })
        );
    } else {
        println!(
            "cancelled {} never-started execution(s) for {work_item_id}:",
            cancelled.len()
        );
        for execution in &cancelled {
            println!("  {} ({})", execution.id, execution.status);
        }
    }
    Ok(())
}

async fn cancel_execution_rpc(
    socket_path: &Option<String>,
    json: bool,
    execution_id: String,
    reason: Option<String>,
    queued_only: bool,
    verb_label: &str,
) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&FrontendRequest::CancelExecution {
            execution_id: execution_id.clone(),
            reason,
            queued_only,
        })
        .await
        .context("sending CancelExecution")?;
    match response {
        FrontendEvent::ExecutionCancelled { execution } => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&execution).expect("WorkExecution serializes")
                );
            } else {
                println!("cancelled execution {}", execution.id);
                println!("  status:    {}", execution.status);
                if let Some(f) = &execution.finished_at {
                    println!("  finished:  {f}");
                }
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected {verb_label}: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// Parse a transcript tail (`joined` JSONL lines) into normalized events.
///
/// Tries the raw Claude Code / Codex rollout schema first — both dialects'
/// raw on-disk records are directly schema-detectable, so this succeeds for
/// them without touching `driver_slug`. When that fails (e.g. Grok's ACP
/// `session/update` envelope, which carries no top-level `type` field at
/// all), falls back to reshaping through the run's own driver — the same
/// normalizer `driver_transcript::parse_execution_transcript` already uses
/// for the app UI's transcript viewer and the Stop-boundary marker scans —
/// before parsing again. `driver_slug` unresolvable (unknown/missing driver)
/// surfaces the original schema error rather than silently rendering empty.
fn parse_transcript_tail_events(
    joined: &str,
    driver_slug: Option<&str>,
    transcript_path: &str,
) -> Result<Vec<boss_engine::transcript_markdown::TranscriptEvent>> {
    match boss_engine::transcript_markdown::parse_transcript_checked(joined) {
        Ok(events) => Ok(events),
        Err(err) => {
            let normalizer = driver_slug.and_then(|slug| {
                boss_engine::driver::DriverRegistry::default()
                    .require_for_transcript(slug)
                    .ok()
            });
            match normalizer {
                Some(driver) => {
                    let events =
                        boss_engine::driver_transcript::parse_transcript_with_driver(Some(driver.as_ref()), joined);
                    let has_content = joined.lines().any(|line| !line.trim().is_empty());
                    if events.is_empty() && has_content {
                        Err(anyhow::anyhow!("{err}")).with_context(|| format!("rendering transcript {transcript_path}"))
                    } else {
                        Ok(events)
                    }
                }
                None => {
                    Err(anyhow::anyhow!("{err}")).with_context(|| format!("rendering transcript {transcript_path}"))
                }
            }
        }
    }
}

const GET_EXECUTION_TRANSCRIPT_PATH: &str = "/boss.client.v1.RunsService/GetExecutionTranscript";

pub(crate) async fn agents_transcript(
    socket_path: &Option<String>,
    json: bool,
    agent: String,
    lines: usize,
    format: TranscriptFormat,
    no_tools: bool,
) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;

    // For live workers resolve via the registry. For a worker the engine has
    // lost live-track of but durable state / the app still account for,
    // resolve via the hosted-pane roster — this needs no liveness at all,
    // since TailRunTranscript reads `work_runs.transcript_path` from the DB
    // regardless of whether the process is still running. For completed/
    // terminal executions absent from both, fall through and let the engine
    // query the DB directly. The engine's resolve_transcript_for_tail
    // handles both the exec_* and run_* namespaces, so passing the raw ref
    // works for either id form. Friendly ids are tried as live-worker
    // references after the live registry and hosted-pane roster, while
    // slot-shaped references and crew names remain worker-resolution errors.
    let run_id = match resolve_agent_ref(&agent, &states) {
        Ok(state) => state.run_id.clone(),
        Err(err) => {
            let hosted = fetch_hosted_pane_statuses(&mut client).await?;
            if let Some(pane) = resolve_hosted_pane_ref(&agent, &hosted)? {
                pane.run_id.clone()
            } else if !work_item_fallback_eligible(&agent) {
                return Err(err);
            } else if let Some(state) = resolve_tnnn_to_live_worker(&mut client, &agent, &states).await? {
                state.run_id.clone()
            } else {
                agent.clone()
            }
        }
    };

    use boss_protocol_client_operator::v1::{GetExecutionTranscriptRequest, TranscriptFormat as ProtoTranscriptFormat};
    let proto_format = match format {
        TranscriptFormat::Text => ProtoTranscriptFormat::Text,
        TranscriptFormat::Jsonl => ProtoTranscriptFormat::Jsonl,
        TranscriptFormat::Markdown => ProtoTranscriptFormat::Markdown,
    };
    let api = crate::api_client::ApiClient::connect(socket_path, crate::api_client::PermissionHint::CoordinatorAllowed)
        .await?;
    let runs_client = api.runs_client();
    let mut chunk_offset = 0u64;
    let mut assembled: Option<boss_protocol_client_operator::v1::GetExecutionTranscriptResponse> = None;
    loop {
        let outcome = api
            .call_domain_outcome(GET_EXECUTION_TRANSCRIPT_PATH, || {
                let mut runs_client = runs_client.clone();
                let body = GetExecutionTranscriptRequest {
                    run_id: run_id.clone(),
                    lines: lines as u64,
                    format: proto_format as i32,
                    no_tools,
                    chunk_offset,
                    max_response_bytes: 0,
                };
                async move {
                    runs_client
                        .get_execution_transcript(crate::api_client::request(body))
                        .await
                        .map_err(|status| {
                            if status.code() == tonic::Code::FailedPrecondition
                                && crate::api_client::disabled_flag_from_status(&status).is_none()
                            {
                                tonic::Status::failed_precondition(format!(
                                    "engine rejected transcript tail: {}",
                                    status.message()
                                ))
                            } else {
                                status
                            }
                        })
                }
            })
            .await?;
        match outcome {
            crate::api_client::ApiCallOutcome::Ok(response) => {
                let page = response.into_inner();
                let next = page.next_chunk_offset;
                match assembled.as_mut() {
                    None => assembled = Some(page),
                    Some(acc) => {
                        acc.lines.extend(page.lines);
                        acc.events.extend(page.events);
                        if let Some(rendered_chunk) = page.rendered {
                            acc.rendered.get_or_insert_with(String::new).push_str(&rendered_chunk);
                        }
                        acc.next_chunk_offset = None;
                    }
                }
                match next {
                    Some(next_offset) if next_offset > chunk_offset => chunk_offset = next_offset,
                    Some(_) => {
                        anyhow::bail!("server returned non-advancing next_chunk_offset for GetExecutionTranscript")
                    }
                    None => {
                        return render_transcript_api_response(json, format, assembled.expect("assembled response"));
                    }
                }
            }
            crate::api_client::ApiCallOutcome::DisabledByFlag { flag, message } => {
                if assembled.is_some() {
                    anyhow::bail!(
                        "engine disabled `{GET_EXECUTION_TRANSCRIPT_PATH}` mid-read: {message}; run `bossctl flags set {flag} on`"
                    );
                }
                return agents_transcript_legacy(&mut client, json, run_id, lines, format, no_tools).await;
            }
        }
    }
}

fn render_transcript_api_response(
    json: bool,
    format: TranscriptFormat,
    response: boss_protocol_client_operator::v1::GetExecutionTranscriptResponse,
) -> Result<()> {
    let transcript_path = response.transcript_path;
    let truncated = response.truncated;
    if format == TranscriptFormat::Text || format == TranscriptFormat::Markdown {
        let rendered = response
            .rendered
            .ok_or_else(|| anyhow::anyhow!("missing rendered transcript in GetExecutionTranscript response"))?;
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "run_id": response.run_id,
                    "transcript_path": transcript_path,
                    "rendered": rendered,
                    "truncated": truncated,
                })
            );
        } else {
            if truncated {
                println!(
                    "transcript {transcript_path} (showing last {} lines; older content omitted)",
                    response.line_count
                );
            } else {
                println!("transcript {transcript_path} ({} lines)", response.line_count);
            }
            print!("{rendered}");
        }
        return Ok(());
    }
    if json {
        println!(
            "{}",
            serde_json::json!({
                "run_id": response.run_id,
                "transcript_path": transcript_path,
                "lines": response.lines,
                "truncated": truncated,
            })
        );
    } else {
        if truncated {
            println!(
                "transcript {transcript_path} (showing last {} lines; older content omitted)",
                response.lines.len()
            );
        } else {
            println!("transcript {transcript_path} ({} lines)", response.lines.len());
        }
        for line in response.lines {
            println!("{line}");
        }
    }
    Ok(())
}

/// Previous legacy-socket + client-side transcript parsing path, kept only
/// while the `client_operator_api` kill switch is off.
async fn agents_transcript_legacy(
    client: &mut BossClient,
    json: bool,
    run_id: String,
    lines: usize,
    format: TranscriptFormat,
    no_tools: bool,
) -> Result<()> {
    let response = client
        .send_request(&FrontendRequest::TailRunTranscript {
            run_id: run_id.clone(),
            lines,
        })
        .await
        .context("sending TailRunTranscript")?;
    match response {
        FrontendEvent::RunTranscriptTail {
            run_id: returned,
            transcript_path,
            lines: tail,
            truncated,
            driver,
        } => {
            let render_opts = boss_engine::transcript_markdown::RenderOpts {
                hide_tools: no_tools,
                ..Default::default()
            };
            if format == TranscriptFormat::Text || format == TranscriptFormat::Markdown {
                let joined = tail.join("\n");
                let events = parse_transcript_tail_events(&joined, driver.as_deref(), &transcript_path)?;
                let rendered = if format == TranscriptFormat::Markdown {
                    let segments = boss_engine::transcript_markdown::events_to_segments(&events, &render_opts);
                    boss_engine::transcript_markdown::segments_to_markdown(&segments)
                } else {
                    boss_engine::transcript_markdown::render_text(&events, &render_opts)
                };
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "run_id": returned,
                            "transcript_path": transcript_path,
                            "rendered": rendered,
                            "truncated": truncated,
                        })
                    );
                } else {
                    if truncated {
                        println!(
                            "transcript {transcript_path} (showing last {} lines; older content omitted)",
                            tail.len()
                        );
                    } else {
                        println!("transcript {transcript_path} ({} lines)", tail.len());
                    }
                    print!("{rendered}");
                }
                return Ok(());
            }
            // TranscriptFormat::Jsonl — dump raw JSONL lines.
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "run_id": returned,
                        "transcript_path": transcript_path,
                        "lines": tail,
                        "truncated": truncated,
                    })
                );
            } else {
                if truncated {
                    println!(
                        "transcript {transcript_path} (showing last {} lines; older content omitted)",
                        tail.len()
                    );
                } else {
                    println!("transcript {transcript_path} ({} lines)", tail.len());
                }
                for line in tail {
                    println!("{line}");
                }
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected transcript tail: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// Mark the execution behind `agent` as `orphaned` (terminal) without
/// releasing its cube workspace lease.
///
/// Resolves `agent` (run id, slot id, or crew name) the same way every
/// other `agents` verb does: the live-worker list, then the engine's
/// durable/hosted-pane roster — the fix this whole change is about, since
/// `reap` exists precisely for a worker the live registry has already
/// lost. As a last resort, a reference that misses both but has the
/// shape of a run/execution id is forwarded to the engine raw (mirrors
/// `agents stop`) — a pane already torn down everywhere but its own DB
/// row has no name or slot left to resolve by.
pub(crate) async fn agents_reap(socket_path: &Option<String>, json: bool, agent: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let run_id = match resolve_agent_ref_or_work_item(&mut client, &agent, &states).await {
        Ok(run_id) => run_id,
        Err(_) if looks_like_execution_id(&agent) => agent.clone(),
        Err(err) => return Err(err),
    };
    let response = client
        .send_request(&FrontendRequest::ReapRun { run_id: run_id.clone() })
        .await
        .context("sending ReapRun")?;
    match response {
        FrontendEvent::RunReaped {
            run_id: returned,
            execution,
        } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "reaped",
                        "run_id": returned,
                        "execution": execution,
                    })
                );
            } else {
                println!("reaped run {returned}");
                println!("  execution:        {}", execution.id);
                println!("  status:           {}", execution.status);
                if let Some(ws) = &execution.cube_workspace_id {
                    println!("  workspace_id:     {ws}  (preserved for re-lease)");
                }
                if let Some(path) = &execution.workspace_path {
                    println!("  workspace_path:   {path}");
                }
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected reap: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

pub(crate) async fn agents_pools(socket_path: &Option<String>, json: bool) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&FrontendRequest::WorkerPoolSummary)
        .await
        .context("sending WorkerPoolSummary")?;
    match response {
        FrontendEvent::WorkerPoolSummaryResult { pools } => {
            if json {
                println!("{}", serde_json::json!({ "pools": pools }));
            } else {
                for pool in &pools {
                    let cap_suffix = pool
                        .effective_cap
                        .map(|cap| format!("  [concurrency cap: {cap}]"))
                        .unwrap_or_default();
                    println!(
                        "{}: {}/{} claimed ({} idle){}",
                        pool.name,
                        pool.claims.len(),
                        pool.capacity,
                        pool.idle,
                        cap_suffix,
                    );
                    for claim in &pool.claims {
                        let status = claim.execution_status.as_deref().unwrap_or("?");
                        let work_item = claim.work_item_id.as_deref().unwrap_or("-");
                        let flag = if claim.live { "" } else { "  <-- LEAKED?" };
                        // A spilled claim sits in this pool's slot but is
                        // someone else's work — say so, or the reader will
                        // miscount per-pool load.
                        let spilled = claim
                            .spilled_from_pool
                            .as_deref()
                            .map(|from| format!("  (spilled from {from})"))
                            .unwrap_or_default();
                        println!(
                            "  {}  execution={}  status={}  work_item={}{}{}",
                            claim.worker_id, claim.execution_id, status, work_item, spilled, flag,
                        );
                    }
                }
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected pool summary: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

fn print_live_state(json: bool, state: &LiveWorkerState) {
    print!("{}", live_state_text(json, state, None, None));
}

/// The live-state report, followed by the stored failure text of the
/// worker's latest run and execution. In JSON the live fields stay at the top
/// level and an `errors` object is added next to them.
fn live_state_text(
    json: bool,
    state: &LiveWorkerState,
    run: Option<&WorkRun>,
    execution: Option<&WorkExecution>,
) -> String {
    let mut out = String::new();
    if json {
        let mut value = serde_json::to_value(state).expect("LiveWorkerState serializes");
        if let Some(object) = value.as_object_mut() {
            object.insert("errors".to_owned(), stored_errors_json(run, execution));
        }
        outln!(out, "{value}");
        return out;
    }
    outln!(out, "slot {} ({})", state.slot_id, state.name);
    outln!(out, "  run:           {}", state.run_id);
    outln!(out, "  model:         {}", state.model);
    outln!(out, "  activity:      {}", state.activity.as_str());
    outln!(out, "  shell_pid:     {}", state.shell_pid);
    if state.held {
        outln!(out, "  held:          true (exempt from idle-park/auto-reap sweeps)");
    }
    if let Some(reason) = &state.wait_reason {
        let expiry = local_wait_expiry(state.wait_expires_at.as_deref(), "unknown");
        outln!(out, "  wait:          {reason} (expires {expiry})");
    }
    if let Some(recovery) = recovery_caption(state) {
        outln!(out, "  recovery:      {recovery}");
    }
    if let Some(id) = state.owning_work_item_id.as_ref().or(state.work_item_id.as_ref()) {
        outln!(out, "  work_item:     {id}");
    }
    if let Some(name) = state.owning_work_item_title.as_ref().or(state.work_item_name.as_ref()) {
        outln!(out, "  work_item_name:{name}");
    }
    if let Some(product) = &state.product_name {
        outln!(out, "  product:       {product}");
    }
    if let Some(task) = task_short_label(state) {
        outln!(out, "  task:          {task}");
    }
    if let Some(pr) = state.pr_url.as_deref().and_then(pr_compact_label) {
        outln!(out, "  pr:            {pr}");
    }
    if let Some(id) = &state.execution_id {
        outln!(out, "  execution:     {id}");
    }
    // Attributed pool + execution kind (stamped at spawn). Shown so
    // `agents status`/`list` can diagnose pool routing without joining
    // the execution table — independent of physical slot occupancy
    // (spilled automation still reports pool=automation).
    if let Some(pool) = &state.pool {
        outln!(out, "  pool:          {pool}");
    }
    if let Some(kind) = &state.kind {
        outln!(out, "  kind:          {kind}");
    }
    if let Some(agent_type) = &state.agent_type {
        outln!(out, "  type:          {agent_type}");
    }
    if let Some(project) = project_status_label(state) {
        outln!(out, "  project:       {project}");
    }
    if let Some(host) = &state.host_id {
        outln!(out, "  host:          {host}");
    }
    if let Some(ts) = &state.started_at {
        outln!(out, "  started_at:    {ts}");
    }
    if let Some(tool) = &state.current_tool {
        outln!(out, "  current_tool:  {tool}");
    }
    if let Some(ts) = &state.last_event_at {
        outln!(out, "  last_event_at: {ts}");
    }
    if let Some(ts) = &state.last_tool_ended_at {
        outln!(out, "  last_tool_end: {ts}");
    }
    for line in experiments::status_lines(&state.experiments) {
        outln!(out, "{line}");
    }
    for line in stored_error_lines(run, execution) {
        outln!(out, "{line}");
    }
    out
}

/// `agents status` project line. An absent project means the work is
/// Unfiled, but only once the engine reports metadata at all (it stamps
/// `host_id` on every dispatched worker); an older engine reports neither,
/// and claiming "Unfiled" for it would be a guess.
fn project_status_label(state: &LiveWorkerState) -> Option<String> {
    match (&state.project_name, &state.project_id) {
        (Some(name), Some(id)) => Some(format!("{name} ({id})")),
        (None, Some(id)) => Some(id.clone()),
        (_, None) if state.host_id.is_some() => Some("Unfiled".to_owned()),
        (_, None) => None,
    }
}

/// `T<n>` for tasks and chores, `P<n>` for projects; `None` without a short id.
fn task_short_label(state: &LiveWorkerState) -> Option<String> {
    let short_id = state.work_item_short_id?;
    let prefix = if state
        .owning_work_item_id
        .as_deref()
        .or(state.work_item_id.as_deref())
        .is_some_and(|id| id.starts_with("proj_"))
    {
        'P'
    } else {
        'T'
    };
    Some(format!("{prefix}{short_id}"))
}

/// `repo#n` from a GitHub `/pull/<n>` URL, dropping the owner.
fn pr_compact_label(url: &str) -> Option<String> {
    boss_github::pr_url::parse_pr_url_parts(url).map(|(_, repo, n)| format!("{repo}#{n}"))
}

fn print_live_state_short(state: &LiveWorkerState, tmux: TmuxListEvidence<'_>) {
    println!("{}", format_live_state_short(state, tmux));
}

/// Why a live-list row has no `TmuxWorkerStatus`. The absent-status causes
/// are distinguished in the rendered row: an engine that could not answer
/// renders `probe_unavailable`, and an answered-but-rowless worker renders
/// `no_status`.
#[derive(Debug, Clone, Copy)]
enum TmuxListEvidence<'a> {
    /// `ListTmuxWorkerStatuses` failed (older engine, RPC error).
    FetchFailed,
    /// The engine answered, but this worker had no row.
    Missing,
    Present(&'a TmuxWorkerStatus),
}

/// One-line `agents list --all` rendering for a durable occupant with no
/// live-state entry. Points at `agents stop`; retiring the pane is refused for
/// such a run, so the hint is deliberately absent.
fn durable_occupant_list_line(pane: &HostedPaneStatus, status: &str) -> String {
    format!(
        "slot {}  {}  run={}  DURABLE OCCUPANT `{status}` WITH NO LIVE-STATE — \
         run `bossctl agents stop {}`",
        pane.slot_id, pane.crew_name, pane.run_id, pane.run_id,
    )
}

/// Multi-line detail rendering for the same state; see
/// [`durable_occupant_list_line`].
fn durable_occupant_detail_lines(pane: &HostedPaneStatus, status: &str) -> String {
    format!(
        "  state: durable occupant `{status}` with no live-state entry\n  \
         durable status says a worker should exist; no live-state entry.\n  \
         run `bossctl agents stop {}`.",
        pane.run_id
    )
}

/// Render a [`HostedPaneStatus`] resolved from the durable/hosted-pane
/// roster — reached only when the live-registry lookup already missed
/// (see [`agents_status`]), so this covers exactly the case the live
/// `LiveWorkerState` detail (model, activity, current tool) isn't
/// available for.
fn hosted_pane_status_text(
    json: bool,
    pane: &HostedPaneStatus,
    run: Option<&WorkRun>,
    execution: Option<&WorkExecution>,
) -> String {
    let mut out = String::new();
    if json {
        outln!(out, "{}", hosted_pane_status_json(pane, run, execution));
        return out;
    }
    outln!(out, "slot {} ({}) — run {}", pane.slot_id, pane.crew_name, pane.run_id);
    match &pane.state {
        HostedPaneState::Live => {
            // Reachable only if the worker went live in the gap between the
            // `ListWorkerLiveStates` and `ListHostedPaneStatuses` round
            // trips — vanishingly rare, and harmless: the caller just
            // re-runs the command a moment later for full live detail.
            outln!(
                out,
                "  state: live (just resolved via durable state; re-run for full live detail)"
            );
        }
        HostedPaneState::LiveProcessNoRegistry { evidence } => {
            outln!(out, "  state: terminal entry, live process ({evidence})");
            outln!(
                out,
                "  the engine has no live run tracked for this worker, but its process is still running."
            );
            outln!(
                out,
                "  `bossctl agents stop {}` or `bossctl agents retire-pane {}` will reap it.",
                pane.run_id,
                pane.slot_id
            );
        }
        HostedPaneState::DurableOccupantNoRegistry { status } => {
            outln!(out, "{}", durable_occupant_detail_lines(pane, status));
        }
        HostedPaneState::OccupancyInconclusive { evidence } => {
            outln!(out, "  state: occupancy inconclusive ({evidence})");
            outln!(
                out,
                "  resolve the probe failure, or run `bossctl agents stop {}` then `bossctl agents retire-pane {}`.",
                pane.run_id,
                pane.slot_id
            );
        }
        HostedPaneState::Husk => {
            outln!(
                out,
                "  state: husk (app viewer only, no engine-tracked run, no live process)"
            );
            outln!(out, "  retire with `bossctl agents retire-pane {}`", pane.slot_id);
        }
    }
    if let Some(title) = &pane.task_title {
        outln!(out, "  work_item:     {title}");
    }
    if let Some(summary) = &pane.summary {
        outln!(out, "  summary:       {summary}");
    }
    if let Some(execution) = execution {
        for line in experiments::status_lines(&execution.experiments) {
            outln!(out, "{line}");
        }
    } else {
        outln!(out, "  experiments:   unknown (execution record could not be read)");
    }
    for line in stored_error_lines(run, execution) {
        outln!(out, "{line}");
    }
    out
}

fn hosted_pane_status_json(
    pane: &HostedPaneStatus,
    run: Option<&WorkRun>,
    execution: Option<&WorkExecution>,
) -> serde_json::Value {
    serde_json::json!({
        "slot_id": pane.slot_id,
        "run_id": pane.run_id,
        "crew_name": pane.crew_name,
        "state": pane.state,
        "summary": pane.summary,
        "task_title": pane.task_title,
        "experiments": execution.map(|execution| &execution.experiments),
        "errors": stored_errors_json(run, execution),
    })
}

/// One-line `agents list` row for a live worker. Pure so tests can pin
/// the pool + exec-kind columns without capturing stdout.
fn format_live_state_short(state: &LiveWorkerState, tmux: TmuxListEvidence<'_>) -> String {
    let tool = state.current_tool.as_deref().unwrap_or("-");
    let work_item = state
        .owning_work_item_id
        .as_deref()
        .or(state.work_item_id.as_deref())
        .unwrap_or("-");
    let work_item_name = state
        .owning_work_item_title
        .as_deref()
        .or(state.work_item_name.as_deref())
        .unwrap_or("-");
    // `pool` / `kind` always print (as `-` when unset) so a glance at
    // `agents list` shows attributed routing even for test / direct-
    // launch spawns that never stamped them. Values match
    // `LiveWorkerState::{pool,kind}` — `"main"`/`"automation"`/`"review"`
    // and e.g. `"task_implementation"` / `"pr_review"`.
    let pool = state.pool.as_deref().unwrap_or("-");
    let kind = state.kind.as_deref().unwrap_or("-");
    let agent_type = state.agent_type.as_deref().unwrap_or("-");
    let host = state.host_id.as_deref().unwrap_or("-");
    // Unfiled (no project) prints as `-`; the id, not the free-text name,
    // keeps the column single-token and unambiguous.
    let project = state.project_id.as_deref().unwrap_or("-");
    let started_at = state.started_at.as_deref().unwrap_or("-");
    let mut line = format!(
        "slot {}  name={}  run={}  model={}  activity={}  pool={}  kind={}  type={}  project={}  host={}  started_at={}  tool={}  work_item={}  work_item_name=\"{}\"",
        state.slot_id,
        state.name,
        state.run_id,
        state.model,
        state.activity.as_str(),
        pool,
        kind,
        agent_type,
        project,
        host,
        started_at,
        tool,
        work_item,
        work_item_name,
    );
    if boss_protocol::worker_identity::is_overflow_slot(state.slot_id) {
        line.push_str("  overflow=true");
    }
    // The same product / task / PR the app's pane header shows, as resolved by
    // the engine (a review-guide run resolves to its root task and PR).
    line.push_str(&format!(
        "  product=\"{}\"  task={}  pr={}",
        state.product_name.as_deref().unwrap_or("-"),
        task_short_label(state).unwrap_or_else(|| "-".to_owned()),
        state
            .pr_url
            .as_deref()
            .and_then(pr_compact_label)
            .unwrap_or_else(|| "-".to_owned()),
    ));
    // Surfaced whenever the transient-recovery sweep is actively nudging
    // this slot — without this an auto-recovering worker prints as plain
    // `activity=idle`, indistinguishable from a normally-finished turn.
    if let Some(recovery) = recovery_caption(state) {
        line.push_str(&format!("  recovery=\"{recovery}\""));
    }
    line.push_str("  ");
    line.push_str(&experiments::short_label(&state.experiments));
    if state.held {
        line.push_str("  held=true");
    }
    if let Some(reason) = &state.wait_reason {
        let expiry = local_wait_expiry(state.wait_expires_at.as_deref(), "-");
        line.push_str(&format!("  wait_reason=\"{reason}\"  wait_expires_at={expiry}"));
    }
    match tmux {
        TmuxListEvidence::Present(status) => {
            let session = status.session_name.as_deref().unwrap_or("-");
            let pane_dead = status.pane_dead.map_or("-", |dead| if dead { "true" } else { "false" });
            let window_activity = status.last_output_at.as_deref().unwrap_or("-");
            line.push_str(&format!(
                "  tmux_session={}  adoption_state={}  pane_dead={}  window_activity_at={}",
                session,
                tmux_adoption_state_label(status.adoption_state),
                pane_dead,
                window_activity,
            ));
        }
        TmuxListEvidence::FetchFailed => {
            line.push_str("  tmux_session=-  adoption_state=probe_unavailable  pane_dead=-  window_activity_at=-")
        }
        TmuxListEvidence::Missing => {
            line.push_str("  tmux_session=-  adoption_state=no_status  pane_dead=-  window_activity_at=-")
        }
    }
    line
}

fn tmux_adoption_state_label(state: TmuxAdoptionState) -> &'static str {
    match state {
        TmuxAdoptionState::NotTmuxHosted => "remote_detached",
        TmuxAdoptionState::Adopted => "adopted",
        TmuxAdoptionState::SessionMissing => "session_missing",
        TmuxAdoptionState::TokenMismatch => "token_mismatch",
        TmuxAdoptionState::ProbeUnavailable => "probe_unavailable",
    }
}

#[path = "agents_experiments.rs"]
mod experiments;
pub(crate) use experiments::agents_prompt;
#[cfg(test)]
#[path = "agents_experiments_tests.rs"]
mod experiments_tests;

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;

/// The engine owns preservation, liveness checks, lease release and auditing.
pub(crate) async fn clear_predecessor(
    socket_path: &Option<String>,
    json: bool,
    work_item_id: String,
    discard_predecessor_work: bool,
) -> Result<()> {
    let response = connect(socket_path)
        .await?
        .send_request(&FrontendRequest::ClearPredecessor {
            work_item_id,
            discard_predecessor_work,
        })
        .await?;
    match response {
        FrontendEvent::PredecessorCleared { message } => {
            if json {
                println!("{}", serde_json::json!({ "message": message }));
            } else {
                println!("{message}");
            }
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => bail!("{message}"),
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}
