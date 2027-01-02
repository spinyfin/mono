//! Creating a fresh coordinator tmux session and composing the
//! session-start handoff brief it receives as its initial prompt.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use boss_protocol::CoordinatorBackend;
use boss_tmux::{DisplayField, NewSession};
use serde_json::json;

use super::handoff_write_recipe::HandoffWriteForm;
use super::{
    CoordinatorSpawn, FRONTEND_SOCKET_ENV, SESSION_SCHEMA_ENV, SPAWN_TOKEN_ENV, SPAWN_TOKEN_OPTION, StartedCoordinator,
    chat_backend, inbox, seed_prompt_nudge_baseline_for_instance,
};
use crate::audit;
use crate::coordinator_handoff::{self, CoordinatorStartReason, HandoffState, PreviousSession, StartBriefInputs};
use crate::engine_control::generate_token;
use crate::spawn_flow::TMUX_SESSION_SCHEMA;
use crate::tmux_session_options::insert_color_environment;
use crate::work::{CoordinatorTmuxRecord, WorkDb};

/// Create a fresh coordinator session. `reason` says why the previous one
/// (if any) is being replaced; it is rendered into the session-start
/// handoff brief the new session receives as its initial prompt (see
/// [`prepare_session_start_brief`]).
pub(super) async fn start_new(
    spawn: &CoordinatorSpawn<'_>,
    reason: CoordinatorStartReason,
) -> Result<StartedCoordinator> {
    let CoordinatorSpawn {
        work_db,
        create_tmux: tmux,
        instance_id,
        session_name,
        model,
        effort,
        working_directory,
        version_probe,
        design_docs,
        engine_socket_path,
        experiment_arms,
        backend,
        chat,
        worker_shell_single_registration,
        ..
    } = *spawn;
    let model = model.trim();
    let driver = chat.map(|ctx| ctx.driver).unwrap_or_default();
    anyhow::ensure!(
        driver != crate::work::CoordinatorDriver::Codex || backend == CoordinatorBackend::Chat,
        "Codex coordinator requires the chat backend"
    );
    if model.is_empty() {
        bail!("coordinator model may not be empty");
    }
    spawn.ensure_session_directory()?;

    // Persist the launch intent before preflight so the supervisor retries
    // failed first starts; unstarted intents keep the predecessor identity.
    let previous = work_db
        .coordinator_tmux_record_for_instance(instance_id)?
        .and_then(|r| PreviousSession::from_record(&r));
    let effort = inbox::non_default_effort(effort);
    let spawn_token = generate_token();
    if backend == CoordinatorBackend::Chat {
        work_db.record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            crate::work::CoordinatorSpawnTarget {
                instance_id,
                session_name,
                spawn_token: &spawn_token,
            },
            (model, effort),
            (driver, None),
            backend,
            (None, experiment_arms, Some(reason.audit_label())),
        )?;
    }
    let chat_plan = if backend == CoordinatorBackend::Chat {
        Some(chat_backend::prepare_chat_launch(tmux, working_directory, chat).await?)
    } else {
        None
    };
    let runtime_version = match chat_plan.as_ref().and_then(|plan| plan.runtime.version()) {
        Some(version) => Some(version),
        None if driver == crate::work::CoordinatorDriver::Claude => version_probe.probe().await,
        None => None,
    };
    let claude_version = (driver == crate::work::CoordinatorDriver::Claude)
        .then(|| runtime_version.clone())
        .flatten();
    let chat_generation_id = chat_plan.as_ref().map(|plan| plan.generation.id().to_owned());
    work_db.record_coordinator_tmux_spawn_intent_with_driver_for_instance(
        crate::work::CoordinatorSpawnTarget {
            instance_id,
            session_name,
            spawn_token: &spawn_token,
        },
        (model, effort),
        (driver, runtime_version.as_deref()),
        backend,
        (
            chat_generation_id.as_deref(),
            experiment_arms,
            Some(reason.audit_label()),
        ),
    )?;
    // Product guidance is read from GitHub before the brief is composed
    // (concurrently per product, each within SESSION_START_FETCH_BUDGET), so
    // the incoming session is bound by product rules on its first turn.
    let (guidance, guidance_error) = crate::coordinator_guidance::load_session_start_guidance(
        design_docs,
        work_db,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
    .await;
    let (initial_prompt, orphaned_notes) = prepare_session_start_brief_for_instance(
        work_db,
        instance_id,
        working_directory,
        previous.as_ref(),
        reason,
        SessionStartGuidance {
            views: &guidance,
            error: guidance_error.as_deref(),
        },
        BriefCredential {
            spawn_token: &spawn_token,
            codex_inline_handoff_write: chat.is_some_and(|ctx| ctx.codex_inline_handoff_write),
            threads_enabled: spawn.threads_enabled,
            structured_handoff_enabled: spawn.structured_handoff_enabled,
        },
    );

    let mut environment = BTreeMap::from([
        (SPAWN_TOKEN_ENV.to_owned(), spawn_token.clone()),
        (SESSION_SCHEMA_ENV.to_owned(), TMUX_SESSION_SCHEMA.to_owned()),
        (
            boss_worker_processes::SINGLE_REGISTRATION_ENV.to_owned(),
            if worker_shell_single_registration { "1" } else { "0" }.to_owned(),
        ),
    ]);
    if let Ok(bin_dir) = std::env::var("BOSS_BIN_DIR")
        && !bin_dir.is_empty()
    {
        environment.insert("BOSS_BIN_DIR".to_owned(), bin_dir.clone());
        environment.insert("BOSS_BIN".to_owned(), format!("{bin_dir}/boss"));
    }
    if let Some(socket) = engine_socket_path {
        environment.insert(FRONTEND_SOCKET_ENV.to_owned(), socket.display().to_string());
    }
    if let Some(app_pid) = spawn.app_pid {
        environment.insert(super::APP_PID_ENV.to_owned(), app_pid.to_string());
    }
    insert_color_environment(&mut environment);

    let command = if let Some(plan) = &chat_plan {
        chat_backend::write_private_initial_prompt(working_directory, &initial_prompt)
            .context("writing private coordinator brief for chat backend")?;
        plan.runtime
            .launch_command(&plan.host_socket, &plan.generation.wire_path())
    } else {
        // Keep one bounded input directory for this singleton session. The relay
        // loads the brief before the next coordinator can replace these files.
        let input_dir = working_directory.with_extension("coordinator-input");
        std::fs::create_dir_all(&input_dir).context("creating private coordinator input home")?;
        crate::driver::initial_prompt::warm_preflight()
            .await
            .context("checking python3 for coordinator terminal input")?;
        crate::driver::initial_prompt::provision(&input_dir, &input_dir, &initial_prompt, &crate::driver::ClaudeDriver)
            .context("provisioning coordinator terminal input")?;
        let launch = inbox::relay_launch_command_with_effort_and_autocompact(
            &input_dir,
            "claude",
            model,
            effort,
            spawn.auto_compact_window,
        );
        format!(
            "{}unset ANTHROPIC_API_KEY; {launch}",
            crate::runner::pane_spawn::path_prepend_clause("BOSS_BIN_DIR")
        )
    };
    crate::tmux_session_options::prepare_server(tmux)
        .await
        .context("preparing Boss tmux server before creating coordinator session")?;
    let exec_host_wrapper = matches!(
        chat_plan.as_ref().map(|plan| &plan.runtime),
        Some(chat_backend::PreparedRuntime::Codex(_))
    );
    tmux.new_session_with_exec_wrapper(
        &NewSession {
            name: session_name.to_owned(),
            environment,
            working_directory: working_directory.to_path_buf(),
            command: command.clone(),
        },
        exec_host_wrapper,
    )
    .await
    .context("creating detached coordinator tmux session")?;
    crate::tmux_session_options::apply(tmux, session_name)
        .await
        .context("applying Boss coordinator tmux session options")?;
    tmux.set_option(session_name, SPAWN_TOKEN_OPTION, &spawn_token)
        .await
        .context("mirroring coordinator spawn token in tmux")?;
    let pane_id = tmux.display_message(session_name, DisplayField::PaneId).await?;

    let chat_service = if let Some(plan) = chat_plan {
        let owned_chat = effort
            .filter(|_| driver == crate::work::CoordinatorDriver::Claude)
            .map(|level| -> Result<_> {
                let mut ctx = chat.cloned().unwrap_or_default();
                ctx.inbound_settings_json = Some(inbox::coordinator_inline_settings_json(
                    ctx.inbound_settings_json.as_deref(),
                    Some(level),
                )?);
                Ok(ctx)
            })
            .transpose()?;
        let effective_chat = owned_chat.as_ref().or(chat);
        Some(
            chat_backend::complete_chat_launch(
                work_db,
                tmux,
                chat_backend::ChatLaunchTarget {
                    instance_id,
                    session_name,
                    spawn_token: &spawn_token,
                    model,
                    working_directory,
                },
                effective_chat,
                plan,
            )
            .await?,
        )
    } else {
        None
    };

    if !work_db.record_coordinator_tmux_session_created_with_pane_for_instance(instance_id, &spawn_token, &pane_id)? {
        if let Some(service) = chat_service {
            service.shutdown().await;
        }
        bail!("coordinator session was created but its metadata intent was replaced");
    }
    if instance_id == boss_protocol::MAIN_COORDINATOR_INSTANCE_ID {
        crate::startup_timing::finish_engine_to_coordinator("engine_start_to_launch");
    }
    seed_prompt_nudge_baseline_for_instance(work_db, instance_id, working_directory);
    // Retired only once the session exists, so a failed start keeps them.
    if let Err(error) = work_db.delete_delivered_orphaned_notes(&orphaned_notes) {
        tracing::warn!(
            instance_id,
            error = %format!("{error:#}"),
            "coordinator handoff: could not retire delivered revoked-phone notes"
        );
    }
    let persisted = work_db.coordinator_tmux_record_for_instance(instance_id).ok().flatten();
    let default_src = effort.map_or("driver_default", |_| "coordinator_setting");
    let effort_source = persisted.as_ref().and_then(|r| r.effort_source.clone());
    Ok(StartedCoordinator {
        record: CoordinatorTmuxRecord {
            driver,
            runtime_version,
            session_name: session_name.to_owned(),
            spawn_token,
            spawn_state: "created".to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
            effort_source: effort_source.or_else(|| Some(default_src.to_owned())),
            launched_claude_version: claude_version,
            spawned_at: persisted.as_ref().and_then(|r| r.spawned_at),
            pane_id: Some(pane_id),
            liveness_passed_at: Some(boss_engine_utils::epoch_time::now_epoch_secs()),
            experiment_arms: persisted.and_then(|r| r.experiment_arms),
            backend,
            chat_generation_id,
            previous_spawn_token: previous.as_ref().map(|p| p.spawn_token.clone()),
            previous_spawned_at: previous.as_ref().and_then(|p| p.spawned_at),
            pending_start_reason: Some(reason.audit_label().to_owned()),
        },
        command,
        chat_service,
    })
}

/// Notes revoked phones left for `main`, plus the delivery keys to retire
/// once the session has started. Empty when the structured-handoff flag is
/// off or the instance is not `main`.
fn load_orphaned_working_notes(
    work_db: &WorkDb,
    instance_id: &str,
    structured_handoff_enabled: bool,
) -> (String, Vec<(String, String)>) {
    if !structured_handoff_enabled || instance_id != crate::work::MAIN_COORDINATOR_INSTANCE_ID {
        return (String::new(), Vec::new());
    }
    match work_db.pending_orphaned_working_notes() {
        Ok(notes) if !notes.is_empty() => {
            let mut section = String::from("\n## Notes from revoked phones\n\n");
            section.push_str(&coordinator_handoff::render_orphaned_working_notes(
                &notes,
                boss_engine_utils::epoch_time::now_epoch_secs(),
            ));
            (section, notes.iter().map(|note| note.delivery_key()).collect())
        }
        Ok(_) => (String::new(), Vec::new()),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "coordinator handoff: could not read revoked-phone notes");
            (String::new(), Vec::new())
        }
    }
}

/// Add the notes revoked phones left for `main` to its start brief, returning
/// the delivery keys to retire once the session has started.
#[cfg(test)]
fn append_orphaned_working_notes(
    brief: &mut String,
    work_db: &WorkDb,
    instance_id: &str,
    structured_handoff_enabled: bool,
) -> Vec<(String, String)> {
    let (section, keys) = load_orphaned_working_notes(work_db, instance_id, structured_handoff_enabled);
    brief.push_str(&section);
    keys
}

/// Product guidance loaded for a session-start brief, with the load failure
/// (if any) that the brief has to report.
pub(super) struct SessionStartGuidance<'a> {
    pub(super) views: &'a [boss_protocol::CoordinatorGuidanceView],
    pub(super) error: Option<&'a str>,
}

/// Who the brief's handoff credential is for and how it may be used.
pub(super) struct BriefCredential<'a> {
    /// Spawn token of the session receiving the brief.
    pub(super) spawn_token: &'a str,
    /// The `codex_coordinator_inline_handoff_write` kill switch: a Codex
    /// session is told to write its handoff inline instead of from stdin.
    pub(super) codex_inline_handoff_write: bool,
    /// The `coordinator_threads` kill switch: when enabled, injects the
    /// engine-rendered `## Active coordinator threads` section.
    pub(super) threads_enabled: bool,
    /// The `coordinator_structured_handoff` kill switch.
    pub(super) structured_handoff_enabled: bool,
}

/// Compose the session-start handoff brief for a fresh coordinator
/// session, persist it under the session directory, and return its text for
/// private terminal delivery.
///
/// If the archived brief cannot be written, return a short recovery prompt that says so and points the
/// session at `boss handoff show` — the incoming session must never start
/// silently, as if there were nothing to hand off, because the engine hit
/// a filesystem error. Every outcome is audited as
/// `coordinator_handoff_brief`.
#[cfg(test)]
pub(super) fn prepare_session_start_brief(
    work_db: &WorkDb,
    working_directory: &Path,
    previous: Option<&PreviousSession>,
    reason: CoordinatorStartReason,
    guidance: &[boss_protocol::CoordinatorGuidanceView],
    guidance_error: Option<&str>,
    credential: BriefCredential<'_>,
) -> String {
    prepare_session_start_brief_for_instance(
        work_db,
        crate::work::MAIN_COORDINATOR_INSTANCE_ID,
        working_directory,
        previous,
        reason,
        SessionStartGuidance {
            views: guidance,
            error: guidance_error,
        },
        credential,
    )
    .0
}

/// Compose the non-secret brief, archive it, then append the private write
/// credential for terminal delivery. Returns the delivered prompt and the
/// revoked-phone note keys already rendered into it (retired after start).
pub(super) fn prepare_session_start_brief_for_instance(
    work_db: &WorkDb,
    instance_id: &str,
    working_directory: &Path,
    previous: Option<&PreviousSession>,
    reason: CoordinatorStartReason,
    guidance: SessionStartGuidance<'_>,
    credential: BriefCredential<'_>,
) -> (String, Vec<(String, String)>) {
    let SessionStartGuidance {
        views: guidance,
        error: guidance_error,
    } = guidance;
    let BriefCredential {
        spawn_token,
        codex_inline_handoff_write,
        threads_enabled,
        structured_handoff_enabled,
    } = credential;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let structured_handoff = if structured_handoff_enabled {
        match work_db.reconcile_v1_handoff_if_needed(now) {
            Ok(crate::work::V1ReconcileOutcome::SupersededByV1Write {
                superseded_count,
                new_carryover_write_id,
            }) => {
                audit::record_event(
                    "coordinator_facts_superseded_by_v1_write",
                    &json!({
                        "superseded_count": superseded_count,
                        "new_carryover_write_id": new_carryover_write_id,
                        "instance_id": instance_id,
                    }),
                );
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    instance_id,
                    error = %format!("{error:#}"),
                    "coordinator handoff: failed to reconcile v1 handoff into carry-over"
                );
            }
        }
        match work_db.structured_handoff_snapshot(instance_id, now) {
            Ok(snapshot) => {
                if let Err(error) = work_db.seed_coordinator_fact_cursor(
                    instance_id,
                    spawn_token,
                    snapshot.current_seq,
                    &snapshot.active_carryover_write_id(),
                    now,
                ) {
                    tracing::warn!(
                        instance_id,
                        error = %format!("{error:#}"),
                        "coordinator handoff: could not seed initial structured fact cursor"
                    );
                }
                Some(snapshot)
            }
            Err(error) => {
                tracing::warn!(
                    instance_id,
                    error = %format!("{error:#}"),
                    "coordinator handoff: could not read structured handoff snapshot"
                );
                None
            }
        }
    } else {
        None
    };
    let crate::work::SuccessorHandoff { state, cas_cursor } =
        work_db.coordinator_successor_handoff(instance_id, previous.map(|p| p.spawn_token.as_str()));
    if let Some(write_id) = cas_cursor {
        let baseline_body = match &state {
            HandoffState::Present(handoff) if handoff.write_id == write_id => Some(handoff.body.as_str()),
            HandoffState::Missing if write_id.is_empty() => Some(""),
            _ => None,
        };
        if let Err(error) = work_db.record_coordinator_handoff_delivered_for_instance(
            instance_id,
            spawn_token,
            &write_id,
            baseline_body,
        ) {
            tracing::warn!(
                instance_id,
                error = %format!("{error:#}"),
                "coordinator handoff: could not record the initial handoff write_id"
            );
        }
    }
    let driver = work_db
        .coordinator_tmux_record_for_instance(instance_id)
        .ok()
        .flatten()
        .map(|r| r.driver)
        .unwrap_or_default();
    let transcript_dir = (driver == crate::work::CoordinatorDriver::Claude)
        .then(|| coordinator_handoff::existing_transcript_dir(working_directory))
        .flatten();
    let (background_activity, background_activity_error) =
        match work_db.gatekeeper_digest(None, coordinator_handoff::START_BRIEF_GATEKEEPER_LIMIT) {
            Ok(digest) => (Some(digest), None),
            Err(error) => {
                tracing::error!(
                    error = %format!("{error:#}"),
                    "coordinator handoff: could not read background coordinator activity"
                );
                (None, Some(format!("{error:#}")))
            }
        };
    let (active_threads, active_threads_truncated, active_threads_error) = if threads_enabled {
        let query_limit = coordinator_handoff::START_BRIEF_ACTIVE_THREADS_LIMIT.saturating_add(1);
        match work_db.list_coordinator_threads(None, false, None, query_limit) {
            Ok(mut threads) => {
                let cap = coordinator_handoff::START_BRIEF_ACTIVE_THREADS_LIMIT as usize;
                let truncated = threads.len() > cap;
                if truncated {
                    threads.truncate(cap);
                }
                (Some(threads), truncated, None)
            }
            Err(error) => {
                tracing::error!(
                    error = %format!("{error:#}"),
                    "coordinator handoff: could not read active coordinator threads"
                );
                (None, false, Some(format!("{error:#}")))
            }
        }
    } else {
        (None, false, None)
    };
    let active_threads_product_slugs = active_threads
        .as_ref()
        .filter(|t| !t.is_empty())
        .and_then(|_| work_db.list_products().ok())
        .map(|products| {
            products
                .into_iter()
                .map(|p| (p.id, p.slug))
                .collect::<std::collections::HashMap<_, _>>()
        });
    let switch_recovery = previous
        .and_then(|prev| coordinator_handoff::load_switch_recovery_for_previous(working_directory, &prev.spawn_token));
    let mut brief = coordinator_handoff::compose_start_brief(
        StartBriefInputs::builder()
            .driver(driver)
            .state(&state)
            .maybe_previous(previous)
            .reason(reason)
            .now_epoch_secs(now)
            .maybe_transcript_dir(transcript_dir.as_deref())
            .guidance(guidance)
            .maybe_guidance_error(guidance_error)
            .maybe_background_activity(background_activity.as_ref())
            .maybe_background_activity_error(background_activity_error.as_deref())
            .maybe_switch_recovery(switch_recovery.as_ref())
            .maybe_active_threads(active_threads.as_deref())
            .maybe_active_threads_product_slugs(active_threads_product_slugs.as_ref())
            .active_threads_truncated(active_threads_truncated)
            .maybe_active_threads_error(active_threads_error.as_deref())
            .maybe_structured_handoff(structured_handoff.as_ref())
            .build(),
    );
    // Archive notes with the non-secret brief, before the credential block.
    let (orphaned_section, orphaned_note_keys) =
        load_orphaned_working_notes(work_db, instance_id, structured_handoff_enabled);
    brief.push_str(&orphaned_section);
    let (handoff_written_at, written_by_previous) = match &state {
        HandoffState::Present(handoff) => (
            Some(handoff.written_at),
            previous.is_some_and(|p| !p.spawn_token.is_empty() && p.spawn_token == handoff.writer_spawn_token),
        ),
        _ => (None, false),
    };
    audit::record_event(
        "coordinator_handoff_brief",
        &json!({
            "outcome": state.audit_outcome(),
            "start_reason": reason.audit_label(),
            "previous_spawn_token": previous.map(|p| p.spawn_token.as_str()),
            "previous_spawned_at": previous.and_then(|p| p.spawned_at),
            "handoff_written_at": handoff_written_at,
            "handoff_written_by_previous_session": written_by_previous,
        }),
    );
    let written = coordinator_handoff::write_start_brief(working_directory, &brief);
    audit::record_event(
        "coordinator_guidance_brief",
        &json!({
            "start_reason": reason.audit_label(),
            "products": crate::coordinator_guidance::audit_summary(guidance),
            "product_list_error": guidance_error,
            "delivery": if written.is_ok() { "brief_written" } else { "brief_unwritable" },
            "write_error": written.as_ref().err().map(|error| format!("{error:#}")),
        }),
    );
    let mut delivered = match written {
        Ok(path) => {
            tracing::info!(
                path = %path.display(),
                outcome = state.audit_outcome(),
                start_reason = reason.audit_label(),
                "coordinator handoff: session-start brief written for the incoming session"
            );
            brief
        }
        Err(error) => {
            let error = format!("{error:#}");
            tracing::error!(
                error = %error,
                "coordinator handoff: could not archive the session-start brief; preparing a private recovery notice instead"
            );
            audit::record_event(
                "coordinator_handoff_brief",
                &json!({
                    "outcome": "brief_unwritable",
                    "handoff_state": state.audit_outcome(),
                    "error": error,
                }),
            );
            let mut recovery = format!(
                "[Boss coordinator session start] The engine could not write your session-start handoff brief \
                 ({error}). Stored handoff state per the engine: {}. Run `boss handoff show` now to read the \
                 stored coordinator handoff, tell the operator in your first reply that the brief could not be \
                 written, and follow the \"Session handoff\" section of your instructions. Product guidance was NOT \
                 delivered. Before product-scoped work, run `boss guidance show` and report each product's \
                 guidance state in your first reply; a failure means unknown rules, not no guidance.",
                state.audit_outcome()
            );
            recovery.push_str(&orphaned_section);
            recovery
        }
    };
    match work_db.coordinator_handoff_authorization_for_instance(instance_id) {
        Ok(Some(authorization)) => {
            let form = HandoffWriteForm::for_driver(driver, codex_inline_handoff_write);
            let (command, structured_hint) = if structured_handoff_enabled {
                (
                    form.notes_command(&authorization),
                    " That saves this session's private working notes (4 KiB cap; `--none` in place of the notes confirms there is nothing to carry over). Discrete shared facts also use this authorization with `boss handoff fact add|update|remove` and `boss handoff retire-legacy`.",
                )
            } else {
                (form.command(&authorization), "")
            };
            delivered.push_str(&format!(
                "\nPrivate handoff write authorization: {authorization}\nUse `{command}`.{instructions}{structured_hint} Never share this credential with subagents or store it in shared files. After compaction, run `boss handoff show --redeliver` to request delivery to this main session.\n",
                instructions = form.instructions(),
            ));
            // The brief is the fresh session's first prompt, so adoption
            // after a later engine restart must not redeliver the credential.
            if let Err(error) =
                work_db.record_coordinator_handoff_authorization_delivered_for_instance(instance_id, spawn_token)
            {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "coordinator handoff: could not record that the brief carries the credential"
                );
            }
        }
        result => {
            tracing::error!(?result, "coordinator handoff authorization unavailable");
            delivered.push_str("\nHandoff authorization is unavailable; report this to the operator.\n");
        }
    }
    (delivered, orphaned_note_keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwritable_brief_requires_guidance_recovery_before_product_work() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".claude"), "not a directory").unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "fallback-token", "opus", None)
            .unwrap();
        let prompt = prepare_session_start_brief(
            &db,
            dir.path(),
            None,
            CoordinatorStartReason::FirstCreation,
            &[],
            None,
            BriefCredential {
                spawn_token: "fallback-token",
                codex_inline_handoff_write: true,
                threads_enabled: true,
                structured_handoff_enabled: true,
            },
        );
        assert!(prompt.contains(&db.coordinator_handoff_authorization().unwrap().unwrap()));
        assert!(
            db.coordinator_handoff_authorization_delivered_to("fallback-token")
                .unwrap(),
            "a brief that carries the credential counts as delivering it"
        );
        assert!(prompt.contains("Product guidance was NOT delivered"), "{prompt}");
        assert!(
            prompt.contains("Before product-scoped work, run `boss guidance show`"),
            "{prompt}"
        );
        assert!(prompt.contains("guidance state in your first reply"), "{prompt}");
        assert!(prompt.contains("boss handoff show --redeliver"), "{prompt}");
    }

    #[test]
    fn unwritable_brief_still_delivers_orphaned_working_notes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".claude"), "not a directory").unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "fallback-token", "opus", None)
            .unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.set_coordinator_reset_notes("- phone note for main", "tok-phone", "device:lost", now)
            .unwrap();
        db.hand_over_revoked_device_notes("device:lost", None, true, now)
            .unwrap();
        let (prompt, keys) = prepare_session_start_brief_for_instance(
            &db,
            crate::work::MAIN_COORDINATOR_INSTANCE_ID,
            dir.path(),
            None,
            CoordinatorStartReason::FirstCreation,
            SessionStartGuidance {
                views: &[],
                error: None,
            },
            BriefCredential {
                spawn_token: "fallback-token",
                codex_inline_handoff_write: true,
                threads_enabled: true,
                structured_handoff_enabled: true,
            },
        );
        assert_eq!(keys.len(), 1);
        assert!(prompt.contains("## Notes from revoked phones"), "{prompt}");
        assert!(prompt.contains("- phone note for main"), "{prompt}");
        assert!(prompt.contains(&db.coordinator_handoff_authorization().unwrap().unwrap()));
        assert!(prompt.contains("Product guidance was NOT delivered"), "{prompt}");
        assert_eq!(db.pending_orphaned_working_notes().unwrap().len(), 1);
    }

    fn codex_db() -> WorkDb {
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent_with_driver(
            "boss-coordinator",
            "codex-token",
            ("gpt-5.3-codex", None),
            (crate::work::CoordinatorDriver::Codex, Some("0.177.3")),
            CoordinatorBackend::Chat,
            (None, None, None),
        )
        .unwrap();
        db
    }

    fn codex_brief(db: &WorkDb, dir: &Path, codex_inline_handoff_write: bool) -> String {
        prepare_session_start_brief(
            db,
            dir,
            None,
            CoordinatorStartReason::FirstCreation,
            &[],
            None,
            BriefCredential {
                spawn_token: "codex-token",
                codex_inline_handoff_write,
                threads_enabled: true,
                structured_handoff_enabled: true,
            },
        )
    }

    #[test]
    fn codex_brief_names_the_inline_write_unless_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        let db = codex_db();
        let authorization = db.ensure_coordinator_handoff_authorization("codex-token").unwrap();
        let inline = codex_brief(&db, dir.path(), true);
        assert!(
            inline.contains(&format!(
                "`{}`",
                HandoffWriteForm::InlineText.notes_command(&authorization)
            )),
            "{inline}"
        );
        assert!(inline.contains(HandoffWriteForm::InlineText.instructions()), "{inline}");
        assert!(
            !inline.contains(&format!("`{}`", HandoffWriteForm::Stdin.notes_command(&authorization))),
            "{inline}"
        );
        let stdin = codex_brief(&db, dir.path(), false);
        assert!(
            stdin.contains(&format!("`{}`.", HandoffWriteForm::Stdin.notes_command(&authorization))),
            "{stdin}"
        );
        assert!(!stdin.contains("--text"), "{stdin}");
    }

    #[test]
    fn codex_start_brief_does_not_recommend_denied_conversation_command() {
        let dir = tempfile::tempdir().unwrap();
        let db = codex_db();
        let prompt = codex_brief(&db, dir.path(), true);
        assert!(
            !prompt.contains("boss coordinator conversation"),
            "Codex brief must not recommend a command the interactive coordinator is denied: {prompt}"
        );
        assert!(prompt.contains("first coordinator session on this engine"), "{prompt}");
    }

    #[test]
    fn start_brief_injects_active_coordinator_threads_alongside_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let db = codex_db();
        let product = db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Boss")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let open = boss_protocol::CoordinatorThreadSummary::builder()
            .id("thr_open")
            .primary_product_id(&product.id)
            .title("NativeLink CAS split")
            .status_line("Active · 1/3 tasks done")
            .creation_trigger(boss_protocol::CoordinatorThreadCreationTrigger::OngoingEffort)
            .created_at(1_700_000_000_000)
            .updated_at(1_700_000_000_000)
            .last_activity_at(1_700_000_000_000)
            .product_ids(vec![product.id.clone()])
            .build();
        let mut closed = open.clone();
        closed.id = "thr_closed".into();
        closed.title = "Closed work".into();
        closed.status = boss_protocol::CoordinatorThreadStatus::Closed;
        db.save_coordinator_thread(&open).unwrap();
        db.save_coordinator_thread(&closed).unwrap();

        let enabled_prompt = prepare_session_start_brief(
            &db,
            dir.path(),
            None,
            CoordinatorStartReason::FirstCreation,
            &[],
            None,
            BriefCredential {
                spawn_token: "codex-token",
                codex_inline_handoff_write: true,
                threads_enabled: true,
                structured_handoff_enabled: true,
            },
        );
        assert!(
            enabled_prompt.contains("## Active coordinator threads"),
            "{enabled_prompt}"
        );
        assert!(enabled_prompt.contains("thr_open"), "{enabled_prompt}");
        assert!(enabled_prompt.contains("NativeLink CAS split"), "{enabled_prompt}");
        assert!(
            enabled_prompt.contains(&format!("[{}]", product.slug)),
            "{enabled_prompt}"
        );
        assert!(!enabled_prompt.contains("thr_closed"), "{enabled_prompt}");

        let disabled_prompt = prepare_session_start_brief(
            &db,
            dir.path(),
            None,
            CoordinatorStartReason::FirstCreation,
            &[],
            None,
            BriefCredential {
                spawn_token: "codex-token",
                codex_inline_handoff_write: true,
                threads_enabled: false,
                structured_handoff_enabled: true,
            },
        );
        assert!(
            !disabled_prompt.contains("## Active coordinator threads"),
            "{disabled_prompt}"
        );
    }

    #[test]
    fn session_start_brief_prefers_an_instance_idle_reap_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        db.set_coordinator_handoff("- main fact", "token-main", 1_756_800_000)
            .unwrap();
        db.record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            crate::work::CoordinatorSpawnTarget {
                instance_id: "device:phone",
                session_name: "boss-coordinator-phone",
                spawn_token: "token-phone",
            },
            ("opus", None),
            (crate::work::CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (Some("gen-phone"), None, Some("idle_reap")),
        )
        .unwrap();
        db.set_coordinator_idle_reap_handoff("- secondary fact", "token-phone", "device:phone", 1_756_800_100)
            .unwrap();
        let prompt = prepare_session_start_brief_for_instance(
            &db,
            "device:phone",
            dir.path(),
            Some(&PreviousSession {
                spawn_token: "token-phone".to_owned(),
                spawned_at: Some(1_756_800_000),
            }),
            CoordinatorStartReason::IdleReap,
            SessionStartGuidance {
                views: &[],
                error: None,
            },
            BriefCredential {
                spawn_token: "token-new",
                codex_inline_handoff_write: true,
                threads_enabled: true,
                structured_handoff_enabled: false,
            },
        )
        .0;
        assert!(prompt.contains("- secondary fact"), "{prompt}");
        assert!(!prompt.contains("- main fact"), "{prompt}");
        assert!(
            prompt.contains("stopped after sitting idle with no attached watchers"),
            "{prompt}"
        );
    }

    /// A phone that was reaped while idle wakes to everything that is shared
    /// and to its own notes, never another session's.
    #[test]
    fn woken_phone_brief_carries_shared_facts_and_its_own_pre_sleep_notes() {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.add_shared_fact(boss_work_db::AddSharedFactInput {
            kind: boss_protocol::SharedFactKind::Decision,
            product_id: None,
            body: "ship on fridays",
            writer_instance_id: "main",
            writer_spawn_token: "token-main",
            expires_at: None,
            now_epoch_secs: now,
        })
        .unwrap();
        db.set_coordinator_reset_notes("- main scratch", "token-main", "main", now)
            .unwrap();
        db.set_coordinator_reset_notes("- phone scratch", "token-phone", "device:phone", now)
            .unwrap();

        let prompt = prepare_session_start_brief_for_instance(
            &db,
            "device:phone",
            dir.path(),
            Some(&PreviousSession {
                spawn_token: "token-phone".to_owned(),
                spawned_at: Some(now - 100),
            }),
            CoordinatorStartReason::IdleReap,
            SessionStartGuidance {
                views: &[],
                error: None,
            },
            BriefCredential {
                spawn_token: "token-new",
                codex_inline_handoff_write: true,
                threads_enabled: true,
                structured_handoff_enabled: true,
            },
        )
        .0;
        assert!(prompt.contains("ship on fridays"), "{prompt}");
        assert!(prompt.contains("- phone scratch"), "{prompt}");
        assert!(!prompt.contains("- main scratch"), "{prompt}");

        db.set_coordinator_reset_notes("", "token-phone", "device:phone", now)
            .unwrap();
        let prompt = prepare_session_start_brief_for_instance(
            &db,
            "device:phone",
            dir.path(),
            None,
            CoordinatorStartReason::IdleReap,
            SessionStartGuidance {
                views: &[],
                error: None,
            },
            BriefCredential {
                spawn_token: "token-newer",
                codex_inline_handoff_write: true,
                threads_enabled: true,
                structured_handoff_enabled: true,
            },
        )
        .0;
        assert!(prompt.contains("WORKING NOTES: NONE"), "{prompt}");
    }

    #[test]
    fn orphaned_working_notes_are_suppressed_with_structured_handoff_off() {
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.set_coordinator_reset_notes("- phone note while off", "tok-phone", "device:lost", now)
            .unwrap();
        db.hand_over_revoked_device_notes("device:lost", None, true, now)
            .unwrap();

        let mut brief = String::new();
        let keys = append_orphaned_working_notes(&mut brief, &db, crate::work::MAIN_COORDINATOR_INSTANCE_ID, false);
        assert!(keys.is_empty(), "flag-off must not return delivery keys");
        assert!(!brief.contains("- phone note while off"), "{brief}");
        assert_eq!(db.pending_orphaned_working_notes().unwrap().len(), 1);
    }

    #[test]
    fn orphaned_working_notes_are_included_once_in_main_brief_and_deleted() {
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        db.set_coordinator_reset_notes("- phone note for main", "tok-phone", "device:lost", now)
            .unwrap();
        db.hand_over_revoked_device_notes("device:lost", None, true, now)
            .unwrap();

        let mut brief = String::new();
        let keys = append_orphaned_working_notes(&mut brief, &db, crate::work::MAIN_COORDINATOR_INSTANCE_ID, true);
        assert_eq!(keys.len(), 1);
        assert!(brief.contains("## Notes from revoked phones"), "{brief}");
        assert!(brief.contains("- phone note for main"), "{brief}");

        db.delete_delivered_orphaned_notes(&keys).unwrap();
        assert!(db.pending_orphaned_working_notes().unwrap().is_empty());

        let mut second_brief = String::new();
        let second_keys =
            append_orphaned_working_notes(&mut second_brief, &db, crate::work::MAIN_COORDINATOR_INSTANCE_ID, true);
        assert!(second_keys.is_empty());
        assert!(!second_brief.contains("- phone note for main"), "{second_brief}");
    }
}
