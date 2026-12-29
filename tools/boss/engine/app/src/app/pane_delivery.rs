//! Verified pane-injection delivery.
//!
//! A pane write — `tmux send-keys` into the worker's durable session —
//! only proves the engine handed bytes to the worker's pty. It does not
//! prove the foreground
//! process treated them as a pending user prompt. Text injected while
//! the worker is idle at its prompt (the `Stop`-boundary probe path)
//! usually becomes its next prompt, and is confirmed by the turn it starts
//! ([`super::parked_delivery`]). Text injected while the worker is actively
//! mid-turn — the urgent `PostToolUse` probe path, and the chore-update
//! auto-notice, which can land at any point in a turn — depends on what
//! the driver's foreground process does with mid-turn stdin: when it
//! does not consume stdin at all, injected bytes survive in the tty input
//! buffer and are later executed by the interactive shell
//! (ghostty-codex-pane-viability investigation, Q2 Layer D, measured
//! against the retired `codex exec` shape). That is a **safety** issue,
//! not hygiene, and it is why the trait default is
//! [`boss_engine_driver::MidTurnPaneInput::Rejects`] — a driver earns
//! `Buffers` by measurement, not by argument.
//!
//! **A buffering driver may fold the write into the running turn.** Codex's
//! bare TUI does: the injected text is queued, delivered at the next
//! tool-call boundary, and answered *inside* the turn that was already
//! running, which emits one turn boundary for the two prompts. Claude
//! defers it into a fresh turn instead. Nothing in this module depends on
//! which — a write either reaches the agent or it does not — but callers
//! that go on to wait for a boundary do depend on it, so "the next turn
//! boundary" below means "the next one the driver actually emits", which for
//! a folding driver is the running turn's own.
//!
//! Before any write, [`ServerState::inject_pane_text_verified`] therefore
//! consults a [`PaneInputPosture`], which combines two orthogonal facts:
//!
//! * the slot's live [`boss_protocol::WorkerActivity`] — is the worker
//!   parked at its prompt ([`boss_protocol::WorkerActivity::accepts_typed_input`]),
//!   mid-turn, pre-session, or gone; and
//! * the run's driver — does its foreground process buffer mid-turn stdin
//!   ([`boss_engine_driver::AgentDriver::mid_turn_pane_input`])?
//!
//! Conflating those two was the delivery bug: the guard refused *every*
//! mid-turn write, and the urgent probe path fires on `PostToolUse` where
//! the activity is `Working` by construction, so `probe --urgent` could
//! never deliver on any driver. Splitting them keeps the refusal exactly
//! where the tty-leak risk is (a driver whose process does not read
//! mid-turn stdin) and lets an interactive TUI take mid-turn input the
//! same way it takes a human's keystrokes.
//!
//! A refusal is surfaced as [`PaneInjectOutcome::NotAcceptingInput`] —
//! never silently dropped.
//!
//! The probe-6 incident originally looked like a silent delivery
//! loss: the engine logged "injected" and the worker ran on for 20+
//! minutes on the stale spec. A 2026-07-13 correction to that
//! incident's spec established the opposite: the worker *had* acted
//! on the updated text — the defect was that delivery was
//! unverifiable, not lost. That reframes what a missing confirmation
//! means: it is evidence of an *observability gap*, not proof the
//! write evaporated. Treating it as proof-of-loss and automatically
//! re-delivering the text (the previous behavior here) risks handing
//! the worker the same instruction twice.
//!
//! When the activity guard passes, this path still closes the
//! observability gap without over-correcting into duplicate delivery:
//! it waits for a `UserPromptSubmit` hook — the CLI's own confirmation
//! that it enqueued something as the next prompt — and, since that hook
//! firing for pane-injected text (as opposed to text the CLI itself
//! echoed) has never been validated end-to-end, it observes a tmux pane
//! echo as a weaker signal and falls back to scanning the worker's session
//! transcript. Only the hook and transcript confirm consumption. Callers that get back
//! [`PaneInjectOutcome::Unconfirmed`] must not treat that as "lost" and
//! auto-redeliver — they should record the unconfirmed state and let
//! whoever is watching the probe topic decide. The interrupting probe
//! path additionally treats a parked `Unconfirmed` as consumed: the
//! turn already ended, the write succeeded, and a missing hook is the
//! known observability gap, not proof of loss.

use super::*;
use boss_engine_runtime::tmux_adoption::TmuxIdentityObservation;
use boss_protocol::WorkerActivity;
use boss_tmux::Tmux;

/// Why a pane has no tmux session to write into. Remote workers (virtual
/// slots) never have one, so they must not be reported as the local
/// missing-identity invariant failure.
pub(super) fn missing_session_identity_message(run_id: &str, slot_id: u8) -> String {
    if slot_id >= boss_engine_runtime::worker_registry::REMOTE_SLOT_BASE {
        format!("pane input is not supported for remote worker {run_id}")
    } else {
        "local worker has no tmux session identity".to_owned()
    }
}

/// Whether a pane write is permitted for a given `(activity, driver)` pair,
/// and if so at which of the two delivery postures.
///
/// Built with [`ServerState::pane_input_posture_for_run`], which resolves the
/// run's driver once and pairs it with the slot's live activity. Keeping this
/// a single value (rather than two separate predicate calls at each site)
/// means the urgent path, the Stop path and `bossctl agents send` cannot drift
/// apart on what they consider injectable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneInputPosture {
    /// The worker is parked at its prompt ([`WorkerActivity::Idle`] /
    /// [`WorkerActivity::WaitingForInput`]). The write becomes the next
    /// prompt immediately; this is safe under every driver.
    Parked,
    /// The worker is mid-turn ([`WorkerActivity::Working`]) and its driver
    /// declares [`boss_engine_driver::MidTurnPaneInput::Buffers`]: the foreground
    /// process is reading stdin, so the write is held in the agent's composer
    /// — the same thing a human gets by typing into the pane while the agent
    /// works.
    ///
    /// *When* the agent then acts on it is the driver's business and differs
    /// between them: Claude submits it as a fresh turn once the current one
    /// ends; Codex's TUI folds it into the running turn, delivering it at the
    /// next tool-call boundary and answering it before that turn's single
    /// boundary. Both are "buffered"; only one of them yields a turn boundary
    /// of its own, which is why nothing downstream may assume one per
    /// delivered prompt.
    MidTurnBuffered,
    /// No write may be issued. Either there is no live state for the slot
    /// (fail closed — unknown is not "accepting"), the worker is pre-session
    /// or terminal, or it is mid-turn on a driver whose foreground process
    /// does not consume mid-turn stdin (the tty-leak case the guard exists
    /// for).
    Refused,
}

impl PaneInputPosture {
    /// Resolve the posture for a live `activity` (None = no live state for
    /// the slot) against a driver's mid-turn stdin behaviour.
    pub(crate) fn resolve(activity: Option<WorkerActivity>, mid_turn: boss_engine_driver::MidTurnPaneInput) -> Self {
        match activity {
            Some(a) if a.accepts_typed_input() => Self::Parked,
            Some(WorkerActivity::Working) if mid_turn.buffers() => Self::MidTurnBuffered,
            _ => Self::Refused,
        }
    }

    /// True when a write may be issued at all.
    pub(crate) fn permits_write(self) -> bool {
        !matches!(self, Self::Refused)
    }

    /// True when the write lands in a mid-turn agent's input buffer rather
    /// than becoming its prompt straight away — the case where "no
    /// `UserPromptSubmit` yet" is expected rather than anomalous.
    pub(crate) fn is_mid_turn(self) -> bool {
        matches!(self, Self::MidTurnBuffered)
    }
}

/// One verified pane-injection request.
///
/// Bundled rather than passed as seven positional arguments so the call sites
/// name what they are supplying — in particular that `transcript_path` /
/// `offset_bytes` are a snapshot the caller took *before* the write (the same
/// one used for reply extraction), so the transcript fallback only ever scans
/// bytes written after the injection.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct PaneInjectRequest<'a> {
    pub(crate) run_id: &'a str,
    pub(crate) slot_id: u8,
    pub(crate) text: String,
    /// Transcript path to fall back to when no `UserPromptSubmit` hook
    /// arrives, or `None` when the run has no transcript recorded yet.
    pub(crate) transcript_path: Option<&'a str>,
    /// Byte length of `transcript_path` at snapshot time; the fallback scan
    /// starts here.
    pub(crate) offset_bytes: u64,
    /// How long to wait for a confirming signal before falling back to the
    /// transcript scan and then reporting `Buffered`/`Unconfirmed`.
    pub(crate) verify_timeout: Duration,
    /// The injectable posture the caller resolved via
    /// [`ServerState::pane_input_posture_for_run`].
    pub(crate) posture: PaneInputPosture,
}

/// Outcome of [`ServerState::inject_pane_text_verified`].
#[derive(Debug)]
pub enum PaneInjectOutcome {
    /// The pane write succeeded and either a matching `UserPromptSubmit`
    /// hook or a transcript scan confirmed the text was consumed.
    Confirmed,
    /// A tmux capture showed the text the engine just pasted. This confirms
    /// only the pane echo, not that the worker consumed it, so callers must
    /// apply the same liveness checks as an unconfirmed pane write.
    PaneEcho,
    /// The pane write succeeded into a mid-turn agent whose driver buffers
    /// stdin ([`PaneInputPosture::MidTurnBuffered`]), and no
    /// `UserPromptSubmit` arrived inside the verification window. Unlike
    /// [`Self::Unconfirmed`] this is the *expected* shape of a successful
    /// mid-turn delivery: the agent is still finishing its turn, so it has
    /// not submitted the buffered text yet and cannot be expected to. The
    /// end-to-end confirmation for this case is the worker's reply at the
    /// next turn boundary the driver emits, which the in-flight probe
    /// machinery already captures.
    ///
    /// For a driver that folds the buffered prompt into the running turn
    /// (Codex's TUI) that boundary is the running turn's own, and the reply
    /// is already inside it — there is no second boundary to wait for and
    /// nothing may wait for one. A `UserPromptSubmit` confirmation is
    /// additionally unreachable on such a driver, because the folded prompt
    /// never starts a turn and so never mints one; the transcript fallback
    /// above is the only signal that can confirm it, and `Buffered` is the
    /// honest answer when neither lands inside the window.
    Buffered,
    /// The pane write succeeded (bytes reached the pty) but neither a
    /// `UserPromptSubmit` hook nor a transcript scan confirmed delivery
    /// before the timeout. This is NOT proof the write was lost — the
    /// worker may have consumed it through a channel this engine can't
    /// yet observe (the probe-6 incident, corrected understanding).
    /// Callers must record this as an observable "unconfirmed" state
    /// rather than treating it as a failure and re-delivering the text.
    Unconfirmed,
    /// Refused before any pty write: the resolved [`PaneInputPosture`] was
    /// [`PaneInputPosture::Refused`] — the slot is pre-session or terminal,
    /// no live state is registered for it, or it is mid-turn on a driver that
    /// does not consume mid-turn stdin. `activity` is `None` when the
    /// registry has no entry for the slot (fail closed — unknown is not
    /// "accepting"). Callers must surface this rather than silently drop the
    /// text or re-issue the write.
    NotAcceptingInput { activity: Option<WorkerActivity> },
    /// The pane write itself failed at the tmux transport.
    /// Carries enough detail for callers that need a typed error
    /// (e.g. [`ServerState::send_input_to_worker`]'s `SendInputError`)
    /// to reconstruct it without re-issuing the write.
    SendFailed(PaneSendFailure),
}

/// Failure detail for [`PaneInjectOutcome::SendFailed`].
#[derive(Debug)]
pub enum PaneSendFailure {
    Tmux(anyhow::Error),
    /// The process that owned the pane immediately before delivery was not
    /// the run's driver. The text was never written; the run has been
    /// terminalized and its slot released before this error is returned.
    DriverExited {
        expected_driver_binary: String,
        observed_process: Option<String>,
    },
    /// The engine could not identify the driver it must see in the foreground.
    /// Fail closed instead of guessing that a live shell is an agent.
    DriverLivenessUnavailable(String),
}

/// What a pane looked like when a write into it started no turn, read back so
/// the cause can be told from the record: text still sitting in the composer,
/// a pane left in a tmux mode, a dialog over the composer, a foreground
/// process that is not the driver.
#[derive(Debug, Default)]
pub(super) struct PaneDeliveryDiagnostics {
    /// `#{pane_in_mode}`: tmux itself was consuming the pane's keys.
    pub(super) pane_in_mode: Option<bool>,
    /// `#{pane_current_command}`.
    pub(super) foreground_command: Option<String>,
    pub(super) activity: Option<WorkerActivity>,
    /// The raw unclipped `capture_pane` output, for classifiers that need
    /// the bottom of the pane intact.
    pub(super) pane_capture: Option<String>,
    /// The last lines of the visible pane, clipped for logs and attention
    /// bodies.
    pub(super) pane_tail: Option<String>,
}

impl PaneDeliveryDiagnostics {
    /// The scalar readings on one line, for a failure reason. The pane text
    /// itself goes to the log and the attention item, not into a reason.
    pub(super) fn summary(&self) -> String {
        fn or_unknown<T: ToString>(value: Option<T>) -> String {
            value.map_or_else(|| "unknown".to_owned(), |value| value.to_string())
        }
        format!(
            "pane_in_mode={}, foreground={}, activity={}",
            or_unknown(self.pane_in_mode),
            or_unknown(self.foreground_command.as_deref()),
            or_unknown(self.activity.map(WorkerActivity::as_str)),
        )
    }
}

/// The last [`PANE_TAIL_LINES`] non-blank lines of `captured`, bounded in
/// bytes. `None` for a blank capture.
fn pane_tail(captured: &str) -> Option<String> {
    const PANE_TAIL_LINES: usize = 20;
    const PANE_TAIL_BYTES: usize = 2000;
    let lines: Vec<&str> = captured.lines().filter(|line| !line.trim().is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    let tail = lines[lines.len().saturating_sub(PANE_TAIL_LINES)..].join("\n");
    Some(boss_engine_utils::string_clip::clip_to_bytes(&tail, PANE_TAIL_BYTES))
}

/// Collapse runs of whitespace (including newlines) to single spaces
/// and trim the ends. Chore-update text can be multi-line, and the
/// TUI's input handling may reflow or re-wrap it before the prompt is
/// recorded, so exact substring matching on raw text is brittle —
/// comparing normalized forms tolerates that without requiring an
/// exact verbatim match.
pub(super) fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Decode JSON string escapes in a raw JSONL chunk.
///
/// The fallback scan reads the file as raw bytes, not parsed JSON, so text
/// is stored escaped: a multi-line injection (`INTERRUPT_NOTICE\n\n{probe}`)
/// holds the two-character sequence `\n`, and a probe containing double
/// quotes holds `\"`. Without decoding, `normalize_ws` cannot collapse the
/// former and the needle never matches the latter. Handles `\n \r \t \b
/// \f \" \\ \/` and `\uXXXX` (including surrogate pairs); an unrecognised
/// escape is kept verbatim.
fn json_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some('u') => {
                chars.next();
                let mut rest = chars.clone();
                let Some(unit) = take_hex4(&mut rest) else {
                    out.push_str("\\u");
                    continue;
                };
                let decoded = if (0xD800..0xDC00).contains(&unit) {
                    let mut after = rest.clone();
                    match (after.next(), after.next(), take_hex4(&mut after)) {
                        (Some('\\'), Some('u'), Some(low)) if (0xDC00..0xE000).contains(&low) => {
                            rest = after;
                            char::from_u32(0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00))
                        }
                        _ => None,
                    }
                } else {
                    char::from_u32(unit)
                };
                out.push(decoded.unwrap_or('\u{FFFD}'));
                chars = rest;
                continue;
            }
            _ => {
                out.push('\\');
                continue;
            }
        }
        chars.next();
    }
    out
}

fn take_hex4(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<u32> {
    let mut value = 0;
    for _ in 0..4 {
        value = value * 16 + chars.next()?.to_digit(16)?;
    }
    Some(value)
}

/// Best-effort check for whether `text` appears anywhere in
/// `transcript_path` past `offset_bytes`. Used as the fallback
/// consumption-confirmation signal when no `UserPromptSubmit` hook arrives
/// in time — deliberately permissive (raw substring over the whole new
/// chunk, not scoped to a particular JSONL message shape) since the
/// point is to catch injected text recorded under a transcript shape
/// this engine doesn't otherwise parse, not to validate structure.
pub(super) async fn transcript_shows_text(transcript_path: &str, offset_bytes: u64, text: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
    let Ok(mut file) = tokio::fs::File::open(transcript_path).await else {
        return false;
    };
    let Ok(metadata) = file.metadata().await else {
        return false;
    };
    if metadata.len() <= offset_bytes {
        return false;
    }
    if file.seek(SeekFrom::Start(offset_bytes)).await.is_err() {
        return false;
    }
    let mut buf = Vec::with_capacity((metadata.len() - offset_bytes) as usize);
    if file.read_to_end(&mut buf).await.is_err() {
        return false;
    }
    let Ok(chunk) = String::from_utf8(buf) else {
        return false;
    };
    let needle = normalize_ws(text.trim());
    if needle.is_empty() {
        return false;
    }
    let normalized = normalize_ws(&chunk);
    if normalized.contains(&needle) {
        return true;
    }
    normalize_ws(&json_unescape(&chunk)).contains(&needle)
}

impl ServerState {
    /// Resolve the tmux handle to deliver into `run_id`'s pane: the durable
    /// socket, unless `run_id`'s recorded identity still lives on the
    /// pre-move `-L boss` server (see [`Self::tmux_for_run`]) — otherwise a
    /// legacy-adopted worker would be reported as unreachable (the posture
    /// check hits a server that never held its session) even while its
    /// agent is alive and working.
    pub(super) fn tmux_for_pane_delivery(&self, run_id: &str) -> anyhow::Result<Tmux> {
        if let Some(tmux) = self
            .pane
            .delivery_tmux_override
            .read()
            .expect("pane delivery tmux override lock poisoned")
            .clone()
        {
            return Ok(tmux);
        }
        let program = self
            .preflight_tmux_program()
            .context("tmux is unavailable for pane delivery")?;
        let socket_tmux = Tmux::from_path_with_socket(program, self.tmux.socket_path.clone())
            .context("creating tmux pane-delivery controller")?;
        let server_label = self
            .work_db
            .tmux_identity_for_execution(run_id)
            .ok()
            .flatten()
            .map(|identity| identity.server_label)
            .unwrap_or_default();
        self.tmux_for_run(&socket_tmux, &server_label)
    }

    /// Register a one-shot waiter for the next `UserPromptSubmit` hook
    /// on `run_id` that matches `match_text`. Returns a token that
    /// identifies exactly this waiter among any others concurrently
    /// registered for the same run — see the `delivery_waiters` field
    /// docs for why a run can have more than one outstanding waiter.
    pub(super) fn register_delivery_waiter(&self, run_id: &str, match_text: &str) -> (u64, oneshot::Receiver<String>) {
        let (tx, rx) = oneshot::channel();
        let token = self.background.next_delivery_token.fetch_add(1, Ordering::Relaxed);
        self.pane
            .delivery_waiters
            .lock()
            .expect("delivery_waiters mutex poisoned")
            .entry(run_id.to_owned())
            .or_default()
            .push(DeliveryWaiter {
                token,
                match_text: normalize_ws(match_text.trim()),
                tx,
            });
        (token, rx)
    }

    /// Drop the delivery waiter identified by `token` (if it's still
    /// present) without resolving it — used when the pane write
    /// itself failed, or when the verification window elapsed,
    /// so no confirmation will ever follow for this specific attempt.
    /// Only removes the matching token, leaving any other waiters for
    /// the same run untouched.
    pub(super) fn take_delivery_waiter(&self, run_id: &str, token: u64) {
        let mut guard = self
            .pane
            .delivery_waiters
            .lock()
            .expect("delivery_waiters mutex poisoned");
        if let Some(waiters) = guard.get_mut(run_id) {
            waiters.retain(|w| w.token != token);
            if waiters.is_empty() {
                guard.remove(run_id);
            }
        }
    }

    /// Resolve the delivery waiter for `run_id` whose `match_text` is
    /// contained in `prompt` (both normalized), if any. Called from
    /// `dispatch_live_worker_state` on every `UserPromptSubmit` hook; a
    /// no-op when nothing matches, which is the ordinary case — most
    /// prompts are the worker's own turns, not engine-injected text.
    /// Matching on content (rather than "the first waiter for this
    /// run") means an unrelated prompt arriving while a wait is
    /// outstanding cannot steal the waiter for different injected text.
    pub(super) fn resolve_delivery_waiter(&self, run_id: &str, prompt: &str, ingress_seq: Option<u64>) {
        let mut guard = self
            .pane
            .delivery_waiters
            .lock()
            .expect("delivery_waiters mutex poisoned");
        let Some(waiters) = guard.get_mut(run_id) else {
            return;
        };
        let normalized_prompt = normalize_ws(prompt);
        let Some(idx) = waiters
            .iter()
            .position(|w| !w.match_text.is_empty() && normalized_prompt.contains(&w.match_text))
        else {
            return;
        };
        let waiter = waiters.remove(idx);
        if waiters.is_empty() {
            guard.remove(run_id);
        }
        drop(guard);
        self.clear_interrupt_boundary_on_prompt_submit(run_id, ingress_seq);
        let _ = waiter.tx.send(prompt.to_owned());
    }

    /// Live activity for `slot_id`, if any, used by the typed-input
    /// guard. Missing state fails closed — see
    /// [`PaneInjectOutcome::NotAcceptingInput`].
    pub(super) fn pane_typed_input_activity(&self, slot_id: u8) -> Option<WorkerActivity> {
        self.live_worker_states.get(slot_id).map(|s| s.activity)
    }

    /// What this run's driver does with mid-turn pane input.
    ///
    /// Fails closed to [`boss_engine_driver::MidTurnPaneInput::Rejects`] when the
    /// driver cannot be resolved (unknown execution, unregistered slug, DB
    /// error). An unresolvable driver is exactly the case where we cannot
    /// rule out the tty-leak, so it must not be treated as buffering.
    pub(super) fn run_mid_turn_pane_input(&self, run_id: &str) -> boss_engine_driver::MidTurnPaneInput {
        // Transcript adoption permits an engine-default fallback for legacy runs
        // with no row. Pane input must retain its stricter fail-closed contract.
        if self.work_db.get_execution(run_id).is_err() {
            return boss_engine_driver::MidTurnPaneInput::Rejects;
        }
        boss_engine_completion::driver_transcript::driver_for_spawned_execution(&self.work_db, run_id).map_or(
            boss_engine_driver::MidTurnPaneInput::Rejects,
            |driver| match driver.pane_input_kill_switch() {
                Some(switch) if !self.feature_flags.is_enabled(switch.flag) => switch.mid_turn,
                _ => driver.mid_turn_pane_input(),
            },
        )
    }

    /// Resolve the full [`PaneInputPosture`] for `run_id` on `slot_id`:
    /// the slot's live activity paired with the run driver's mid-turn stdin
    /// behaviour. Every pane-injection site goes through this so they cannot
    /// disagree about what is injectable.
    pub(super) fn pane_input_posture_for_run(&self, run_id: &str, slot_id: u8) -> PaneInputPosture {
        if let Some(control) = self.boundary_control_for_run(run_id) {
            return if control.input_ready().unwrap_or(false) {
                PaneInputPosture::Parked
            } else {
                PaneInputPosture::Refused
            };
        }
        let activity = self.pane_typed_input_activity(slot_id);
        // Skip the mid-turn capability lookup when activity alone decides.
        // The later transport boundary still resolves the driver's executable
        // for every permitted write, including parked slots, before it can
        // prove the foreground process is an agent rather than a shell.
        if activity.is_some_and(WorkerActivity::accepts_typed_input) {
            return PaneInputPosture::Parked;
        }
        if activity != Some(WorkerActivity::Working) {
            return PaneInputPosture::Refused;
        }
        PaneInputPosture::resolve(activity, self.run_mid_turn_pane_input(run_id))
    }

    /// Persist and visibly reconcile a driver exit observed at the pane-input
    /// boundary. After terminalizing the execution and freeing the worker-pool
    /// claim, release the mapped pane too.
    async fn reconcile_driver_exit(
        &self,
        run_id: &str,
        slot_id: u8,
        expected_driver_binary: &str,
        observed_process: Option<&str>,
    ) {
        tracing::error!(
            run_id,
            slot_id,
            expected_driver_binary,
            observed_process,
            "pane delivery refused: the worker driver is no longer foreground; terminalizing the run before text can reach its shell",
        );
        let reaped = boss_engine_runtime::dead_pid_sweep::reap_driver_exit_at_pane_input(
            self.work_db.as_ref(),
            self.live_worker_states.as_ref(),
            self.execution_coordinator.clone(),
            self.dispatch_events.as_ref(),
            self.cube_client.as_ref(),
            run_id,
        )
        .await;
        let release = self.release_worker_pane(run_id).await;
        tracing::error!(
            run_id,
            slot_id,
            reaped,
            ?release,
            "pane delivery refused after driver exit; reconciliation and pane release completed",
        );
    }

    /// Establish tmux pane death from evidence that actually proves the
    /// process is gone, mirroring what
    /// `stale_worker_sweep::TmuxWorkerTerminalInspector` treats as
    /// [`boss_engine_runtime::stale_worker_sweep::TerminalLiveness::Dead`]: the session no
    /// longer exists, its spawn token no longer matches (a recycled session
    /// name now belongs to a different, later-spawned session), or tmux
    /// itself reports the pane dead (`#{pane_dead}`). A pane whose
    /// foreground command merely differs from the driver binary is
    /// deliberately NOT evidence of death here — that is the normal shape of
    /// the agent running a foreground child. `TmuxWorkerTerminalInspector`
    /// treats the same signal as diagnostic only: a differing foreground
    /// command is not evidence of death, and [`boss_engine_runtime::stale_worker_sweep::classify_semantic_staleness`]
    /// does not consult it for health either. Only session absence, a
    /// spawn-token mismatch, or `#{pane_dead}` may terminalize a run here.
    ///
    /// `Ok(None)` means the pane is alive and a write may proceed; `Ok(Some(evidence))`
    /// means the pane is confirmed dead, with `evidence` carrying a
    /// self-describing diagnostic string (never a bare process name).
    ///
    /// Every token-verified classification this makes (session missing,
    /// dead, or alive — but never a token mismatch, which is not this run's
    /// pane at all) is routed through
    /// [`boss_engine_runtime::tmux_adoption::persist_observed_pane_state`], the same
    /// durable-observation write `TmuxWorkerTerminalInspector` uses. Without
    /// this, a driver-exit discovered here — a second, independent
    /// dead-pane route alongside `app::tmux_teardown`'s completion path —
    /// would terminalize the run without ever recording the observation
    /// that motivated it.
    async fn tmux_pane_confirmed_dead(
        work_db: &WorkDb,
        execution_id: &str,
        tmux: &Tmux,
        session_name: &str,
        expected_spawn_token: &str,
    ) -> anyhow::Result<Option<Option<String>>> {
        let sessions = tmux.list_sessions().await?;
        if !sessions.iter().any(|session| session.name == session_name) {
            boss_engine_runtime::tmux_adoption::persist_observed_pane_state(
                work_db,
                execution_id,
                expected_spawn_token,
                session_name,
                &TmuxIdentityObservation {
                    adoption_state: boss_protocol::TmuxAdoptionState::SessionMissing,
                    pane_dead: None,
                    pane_dead_status: None,
                    window_activity_epoch_secs: None,
                    current_command: None,
                },
            );
            return Ok(Some(None));
        }
        let spawn_token = boss_engine_runtime::tmux_adoption::session_spawn_token(tmux, session_name).await?;
        if spawn_token.as_deref() != Some(expected_spawn_token) {
            return Ok(Some(Some("spawn_token_mismatch".to_owned())));
        }
        let observation = boss_engine_runtime::tmux_adoption::observe_pane_dead_state(tmux, session_name).await?;
        boss_engine_runtime::tmux_adoption::persist_observed_pane_state(
            work_db,
            execution_id,
            expected_spawn_token,
            session_name,
            &observation,
        );
        if observation.pane_dead == Some(true) {
            return Ok(Some(Some(match observation.pane_dead_status {
                Some(status) => format!("pane_dead_status={status}"),
                None => "pane_dead".to_owned(),
            })));
        }
        Ok(None)
    }

    /// Whether a subsequent pane write can actually land for `run_id`.
    ///
    /// Interrupt delivery uses the in-memory session name and can succeed
    /// even when durable tmux identity was never persisted. The write path
    /// cannot: it requires a spawn token on `work_runs`. Call this *before*
    /// interrupting so a healthy worker does not lose its turn and then
    /// receive nothing.
    pub(super) fn pane_write_transport_ready(&self, run_id: &str) -> Result<(), String> {
        let Some(pane) = self.worker_registry.pane_for_run(run_id) else {
            return Err("no worker pane mapped for that run id".to_owned());
        };
        if pane.tmux_session_name.as_ref().is_none_or(|name| name.is_empty()) {
            return Err(missing_session_identity_message(run_id, pane.slot_id));
        }
        match self.work_db.tmux_identity_for_execution(run_id) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err("no durable tmux identity recorded for run".to_owned()),
            Err(err) => Err(format!("tmux identity lookup failed: {err:#}")),
        }
    }

    /// The text `run_id`'s driver will actually deliver for `text`. Falls back
    /// to `text` when no driver can be resolved (the write itself then fails
    /// closed in `send_pane_text_checked`).
    pub(super) fn prepared_pane_text(&self, run_id: &str, text: &str) -> String {
        match self.pane_input_driver(run_id) {
            Ok(driver) => driver.prepare_pane_text(text).into_owned(),
            Err(_) => text.to_owned(),
        }
    }
    /// The only shared text-write primitive. Every caller first resolves a
    /// posture, then reaches this method immediately before it would invoke
    /// `tmux send-keys`. Local workers without a tmux identity fail closed;
    /// a live pane or a cached `Idle` activity is intentionally not sufficient.
    pub(super) async fn send_pane_text_checked(
        &self,
        run_id: &str,
        slot_id: u8,
        text: &str,
    ) -> Result<(), PaneSendFailure> {
        self.send_pane_text_checked_for_probe(run_id, slot_id, text, None).await
    }

    pub(super) async fn send_pane_text_checked_for_probe(
        &self,
        run_id: &str,
        slot_id: u8,
        text: &str,
        probe_id: Option<&str>,
    ) -> Result<(), PaneSendFailure> {
        let driver = self
            .pane_input_driver(run_id)
            .map_err(|err| PaneSendFailure::DriverLivenessUnavailable(format!("{err:#}")))?;
        let expected_driver_binary = driver.descriptor().binary.to_owned();
        let Some(pane) = self.worker_registry.pane_for_run(run_id) else {
            return Err(PaneSendFailure::Tmux(anyhow::anyhow!(
                "no worker pane mapped for that run id"
            )));
        };
        let Some(session_name) = pane.tmux_session_name.filter(|name| !name.is_empty()) else {
            return Err(PaneSendFailure::Tmux(anyhow::anyhow!(
                missing_session_identity_message(run_id, pane.slot_id)
            )));
        };
        let tmux = self.tmux_for_pane_delivery(run_id).map_err(PaneSendFailure::Tmux)?;
        let expected_spawn_token = self
            .work_db
            .tmux_identity_for_execution(run_id)
            .map_err(|err| PaneSendFailure::DriverLivenessUnavailable(format!("tmux identity lookup failed: {err:#}")))?
            .ok_or_else(|| {
                PaneSendFailure::DriverLivenessUnavailable("no durable tmux identity recorded for run".to_owned())
            })?
            .spawn_token;
        match Self::tmux_pane_confirmed_dead(
            self.work_db.as_ref(),
            run_id,
            &tmux,
            &session_name,
            &expected_spawn_token,
        )
        .await
        {
            Ok(Some(pane_dead_status)) => {
                self.reconcile_driver_exit(run_id, slot_id, &expected_driver_binary, pane_dead_status.as_deref())
                    .await;
                return Err(PaneSendFailure::DriverExited {
                    expected_driver_binary,
                    observed_process: pane_dead_status,
                });
            }
            Ok(None) => {
                // The pane is alive: the session exists, its spawn
                // token matches the run row, and tmux does not
                // report the pane as dead. That the pane's
                // foreground command may differ from the driver
                // binary (e.g. the agent is running a foreground
                // `bazel build`) is expected and is NOT evidence the
                // driver exited — `TmuxWorkerTerminalInspector`
                // carries `#{pane_current_command}` as a diagnostic
                // only, and `classify_semantic_staleness` never
                // consults it for health. Only actual proof of
                // death (session absent or `#{pane_dead}`) may
                // terminalize the run.
            }
            Err(err) => {
                return Err(PaneSendFailure::DriverLivenessUnavailable(format!(
                    "terminal liveness probe failed: {err:#}"
                )));
            }
        }
        if self
            .work_db
            .get_execution(run_id)
            .map_err(PaneSendFailure::Tmux)?
            .status
            .is_terminal()
        {
            return Err(PaneSendFailure::Tmux(anyhow::anyhow!(
                "execution is terminal; pane input refused"
            )));
        }
        let tmux = tmux.with_blocking_dialog_markers(driver.blocking_dialog_markers());
        self.guard_pane_provider_limit(run_id, driver.as_ref(), &tmux, &session_name)
            .await
            .map_err(PaneSendFailure::Tmux)?;
        self.leave_pane_modes_before_keys(run_id, &tmux, &session_name)
            .await
            .map_err(PaneSendFailure::Tmux)?;
        // `send_keys` strips trailing newlines itself and submits with a
        // separate Return. Prepare the payload so authorization, paste, and
        // revocation all use the same composer-stable text.
        let text = driver.prepare_pane_text(text);
        let text = text.as_ref();
        let control_options = self.boundary_control_options();
        let control = driver.boundary_control_with_options(run_id, control_options);
        let prepared_text = if self
            .feature_flags
            .is_enabled(boss_feature_flags::PROJECT_PLAN_REVIEW_DELIVERY_FLAG)
        {
            driver.prepare_pane_text(text)
        } else {
            std::borrow::Cow::Borrowed(text)
        };
        let prepared_text = match control.as_ref() {
            Some(control) => std::borrow::Cow::Owned(control.prepare_input(&prepared_text).into_owned()),
            None => prepared_text,
        };
        let submit_settle = control
            .as_ref()
            .and_then(|control| control.pane_submit_settle())
            .unwrap_or_else(|| driver.pane_submit_settle());
        if let Some(control) = control.as_ref() {
            control
                .authorize_input(prepared_text.as_ref())
                .map_err(PaneSendFailure::Tmux)?;
        }
        if let Some(probe_id) = probe_id
            && let Err(error) = self.prepare_wait_resume_write(run_id, probe_id)
        {
            if let Some(control) = control.as_ref() {
                control
                    .revoke_input(prepared_text.as_ref())
                    .map_err(|error| PaneSendFailure::Tmux(error.context(super::wait_resume::WaitResumePreflight)))?;
            }
            return Err(PaneSendFailure::Tmux(
                error.context(super::wait_resume::WaitResumePreflight),
            ));
        }
        let result = tmux
            .send_keys_with_submit_settle(&session_name, prepared_text.as_ref(), submit_settle)
            .await;
        if result.is_err()
            && let Some(control) = control.as_ref()
        {
            control
                .revoke_input(prepared_text.as_ref())
                .map_err(PaneSendFailure::Tmux)?;
        }
        self.settle_pane_input_failure(run_id, &result).await;
        result.map_err(PaneSendFailure::Tmux)
    }

    /// Take `run_id`'s pane out of any tmux mode before keys are sent to it.
    ///
    /// A pane someone has scrolled is in copy-mode, and tmux then consumes
    /// every key itself: typed text runs as copy-mode commands and the Return
    /// is swallowed, so a probe is lost or left unsubmitted in the composer
    /// while every tmux command reports success. Codex sessions run with
    /// `mouse on`, so one wheel tick is enough to put a pane there. Leaving
    /// the mode costs the viewer their scroll position, which is the price of
    /// the worker receiving what it was sent. Logged when it happens, because
    /// it is the one cause of an unanswered write the pane text alone cannot
    /// show afterwards.
    pub(super) async fn leave_pane_modes_before_keys(
        &self,
        run_id: &str,
        tmux: &Tmux,
        session_name: &str,
    ) -> anyhow::Result<()> {
        if tmux
            .leave_pane_modes(session_name)
            .await
            .context("leaving the pane's tmux mode before sending keys")?
        {
            tracing::warn!(
                run_id,
                session = session_name,
                "pane was in a tmux mode (scrolled into copy-mode); left it so the keys reach the \
                 driver instead of being consumed by tmux",
            );
        }
        Ok(())
    }

    /// Read back what `run_id`'s pane looks like. Best-effort: each reading
    /// that cannot be taken is left `None`.
    pub(super) async fn capture_pane_delivery_diagnostics(&self, run_id: &str, slot_id: u8) -> PaneDeliveryDiagnostics {
        let mut diagnostics = PaneDeliveryDiagnostics {
            activity: self.pane_typed_input_activity(slot_id),
            ..PaneDeliveryDiagnostics::default()
        };
        let Some((tmux, session_name)) = self.pane_capture_target(run_id) else {
            return diagnostics;
        };
        diagnostics.pane_in_mode = tmux
            .display_message(&session_name, boss_tmux::DisplayField::PaneInMode)
            .await
            .ok()
            .map(|value| value == "1");
        diagnostics.foreground_command = tmux
            .display_message(&session_name, boss_tmux::DisplayField::PaneCurrentCommand)
            .await
            .ok()
            .filter(|command| !command.is_empty());
        diagnostics.pane_capture = tmux.capture_pane(&session_name).await.ok();
        diagnostics.pane_tail = diagnostics.pane_capture.as_deref().and_then(pane_tail);
        diagnostics
    }

    /// Write `req.text` into `req.run_id`'s worker pane (`req.slot_id`) and
    /// wait up to `req.verify_timeout` for a consumption signal: a matching
    /// `UserPromptSubmit` hook, or (since that hook firing for pane-injected
    /// text has never been validated end-to-end) a scan of the worker's
    /// session transcript. Only those two reads confirm that the CLI
    /// enqueued the write as a prompt rather than merely accepting the pty
    /// bytes.
    ///
    /// **Posture guard (first):** `req.posture` must have been resolved by the
    /// caller via [`Self::pane_input_posture_for_run`]. A
    /// [`PaneInputPosture::Refused`] posture returns
    /// [`PaneInjectOutcome::NotAcceptingInput`] with no bytes written to the
    /// pty — this is the safety guard for foreground processes that do not
    /// consume mid-turn stdin.
    ///
    /// A tmux capture match is **not** confirmation. It yields
    /// [`PaneInjectOutcome::PaneEcho`]: an echo of the engine's own paste,
    /// which callers must run through the same liveness checks as
    /// [`PaneInjectOutcome::Unconfirmed`]. Pane echo is never observed for a
    /// [`PaneInputPosture::MidTurnBuffered`] posture — composer text is the
    /// expected Buffered shape there, and the pane future is gated off so a
    /// capture cannot outrank it. The hook wait still runs for every
    /// injectable posture, including mid-turn, so a folding driver that
    /// submits inside the verification window is recorded Confirmed.
    ///
    /// When neither the hook nor the transcript confirms in time the result
    /// depends on the posture, because "no prompt submitted yet" means
    /// different things in each: a [`PaneInputPosture::Parked`] worker
    /// should have submitted immediately, so that is
    /// [`PaneInjectOutcome::Unconfirmed`]; a
    /// [`PaneInputPosture::MidTurnBuffered`] worker is still finishing its
    /// turn and is *expected* not to have submitted yet, so that is
    /// [`PaneInjectOutcome::Buffered`]. Neither is an error, and neither is
    /// proof of loss — see the module docs for why callers must not
    /// auto-redeliver. Callers that already proved the worker is parked
    /// hand `Unconfirmed` and `PaneEcho` to the parked-delivery watch
    /// rather than treating the write as delivered.
    pub(super) async fn inject_pane_text_verified(&self, req: PaneInjectRequest<'_>) -> PaneInjectOutcome {
        let PaneInjectRequest {
            run_id,
            slot_id,
            text,
            transcript_path,
            offset_bytes,
            verify_timeout,
            posture,
        } = req;
        let activity = self.pane_typed_input_activity(slot_id);
        if !posture.permits_write() {
            tracing::warn!(
                run_id,
                slot_id,
                activity = activity.map(WorkerActivity::as_str),
                "pane injection refused: no injectable posture for this worker/driver pair"
            );
            return PaneInjectOutcome::NotAcceptingInput { activity };
        }

        // Confirmation evidence (hook waiter, transcript, pane echo) must be
        // matched against the text the driver actually delivers, not the raw
        // request. Preparation is idempotent, so `send_pane_text_checked`
        // preparing it again is harmless.
        let text = self.prepared_pane_text(run_id, &text);
        let text = text.as_str();
        // Strip trailing newlines for confirmation matching the way
        // `tmux send-keys` submits with a separate Return, after applying any
        // driver-specific composer normalization so hook/transcript matching
        // sees the exact bytes written to the pane.
        let prepared = self
            .boundary_control_for_run(run_id)
            .map(|control| control.prepare_input(text).into_owned())
            .unwrap_or_else(|| text.to_owned());
        let normalized_text = prepared.trim_end_matches(['\r', '\n']);
        let (token, waiter) = self.register_delivery_waiter(run_id, normalized_text);
        let send_result = self.send_pane_text_checked(run_id, slot_id, &prepared).await;
        if let Err(err) = send_result {
            self.take_delivery_waiter(run_id, token);
            tracing::warn!(?err, run_id, slot_id, "pane injection transport failed");
            return PaneInjectOutcome::SendFailed(err);
        }
        // A pane capture sees our own paste as well as anything the worker
        // renders, so it is only an echo signal. It is useful for a parked
        // worker, but mid-turn composer text is the expected Buffered shape
        // and must never outrank that state. The hook wait still runs for
        // every posture (a folding driver can submit inside this window);
        // only the pane future is gated off when mid-turn.
        enum Evidence {
            Hook,
            PaneEcho,
        }
        let wait_pane = !posture.is_mid_turn();
        let mut pane_visible = std::pin::pin!(async {
            if wait_pane {
                self.wait_until_pane_shows_text(run_id, normalized_text).await;
            } else {
                std::future::pending::<()>().await;
            }
        });
        let evidence = timeout(verify_timeout, async {
            tokio::select! {
                biased;
                result = waiter => {
                    if result.is_ok() {
                        Evidence::Hook
                    } else {
                        // A dropped hook sender is not evidence against
                        // the independent pane poll; keep waiting for it.
                        // Mid-turn parks here until the outer timeout.
                        pane_visible.as_mut().await;
                        Evidence::PaneEcho
                    }
                },
                () = pane_visible.as_mut() => Evidence::PaneEcho,
            }
        })
        .await;
        self.take_delivery_waiter(run_id, token);
        match evidence {
            Ok(Evidence::Hook) => PaneInjectOutcome::Confirmed,
            Ok(Evidence::PaneEcho) => PaneInjectOutcome::PaneEcho,
            Err(_) => {
                if let Some(path) = transcript_path
                    && transcript_shows_text(path, offset_bytes, normalized_text).await
                {
                    tracing::info!(
                        run_id,
                        slot_id,
                        "pane injection confirmed via transcript scan (no UserPromptSubmit observed)",
                    );
                    return PaneInjectOutcome::Confirmed;
                }
                if !posture.is_mid_turn() && self.pane_shows_injected_text(run_id, normalized_text).await {
                    tracing::info!(
                        run_id,
                        slot_id,
                        "pane injection pane echo observed (no UserPromptSubmit observed)",
                    );
                    return PaneInjectOutcome::PaneEcho;
                }
                if posture.is_mid_turn() {
                    // Expected: the agent is still mid-turn, so it has not
                    // submitted the buffered text yet. Not an anomaly, and
                    // not a delivery failure.
                    tracing::info!(
                        run_id,
                        slot_id,
                        "pane injection buffered by a mid-turn agent; the agent submits it when its \
                         composer next drains — for a folding driver that is inside the running turn, \
                         for a deferring one it is the turn after",
                    );
                    return PaneInjectOutcome::Buffered;
                }
                PaneInjectOutcome::Unconfirmed
            }
        }
    }

    /// Poll until `text` is visible in `run_id`'s pane. Combined with
    /// [`timeout`] at the call site so a pane that never shows it does not
    /// hang; this future itself only returns on a positive read.
    async fn wait_until_pane_shows_text(&self, run_id: &str, text: &str) {
        const PANE_CONFIRM_POLL: Duration = Duration::from_millis(200);
        let (tmux, session_name) = match self.pane_capture_target(run_id) {
            Some(target) => target,
            None => std::future::pending::<(Tmux, String)>().await,
        };
        let needle = normalize_ws(text.trim());
        if needle.is_empty() {
            std::future::pending::<()>().await;
        }
        loop {
            if Self::tmux_capture_shows_text(&tmux, &session_name, &needle).await {
                return;
            }
            tokio::time::sleep(PANE_CONFIRM_POLL).await;
        }
    }

    /// True when a tmux capture of `run_id`'s pane contains `text`
    /// (whitespace-normalized). Fail-closed: no tmux session, a capture
    /// error, or a blank pane all answer false — the same class of mistake
    /// as treating a successful `send-keys` as proof of consumption.
    async fn pane_shows_injected_text(&self, run_id: &str, text: &str) -> bool {
        let needle = normalize_ws(text.trim());
        if needle.is_empty() {
            return false;
        }
        let Some((tmux, session_name)) = self.pane_capture_target(run_id) else {
            return false;
        };
        Self::tmux_capture_shows_text(&tmux, &session_name, &needle).await
    }

    pub(super) fn pane_capture_target(&self, run_id: &str) -> Option<(Tmux, String)> {
        let pane = self.worker_registry.pane_for_run(run_id)?;
        let session_name = pane.tmux_session_name?;
        let tmux = self.tmux_for_pane_delivery(run_id).ok()?;
        Some((tmux, session_name))
    }

    async fn tmux_capture_shows_text(tmux: &Tmux, session_name: &str, needle: &str) -> bool {
        let Ok(captured) = tmux.capture_pane(session_name).await else {
            return false;
        };
        if captured.trim().is_empty() {
            return false;
        }
        normalize_ws(&captured).contains(needle)
    }
}

#[cfg(test)]
mod tests {
    //! Behavior tests for the transcript and pane-capture helpers.
    //!
    //! These assert observable outcomes of `normalize_ws` and
    //! `transcript_shows_text` — the correctness-sensitive fallback path
    //! `inject_pane_text_verified` relies on when no `UserPromptSubmit`
    //! hook arrives to confirm injected text. They are deliberately
    //! hermetic: every transcript is a tempfile written in-test, so no
    //! real session transcripts are touched and results are deterministic.

    use super::{PaneInjectOutcome, PaneInjectRequest, PaneInputPosture, normalize_ws, transcript_shows_text};
    use async_trait::async_trait;
    use boss_tmux::{CommandOutput, CommandRunner, Tmux};
    use std::ffi::OsString;
    use std::io::Write;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::tests::{
        register_idle_worker, register_idle_worker_with_driver, register_tmux_identity_for_test, test_server_state,
    };

    struct CaptureRunner {
        output: CommandOutput,
    }

    #[async_trait]
    impl CommandRunner for CaptureRunner {
        async fn run(&self, _program: &Path, args: &[OsString], _cwd: Option<&Path>) -> std::io::Result<CommandOutput> {
            let args = args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>();
            let output = if args.iter().any(|arg| arg == "list-sessions") {
                capture_output(true, "pane-delivery-test\t\n")
            } else if args.iter().any(|arg| arg == "show-environment") {
                capture_output(true, "BOSS_SPAWN_TOKEN=pane-delivery-test-token\n")
            } else if args.iter().any(|arg| arg == "#{pane_dead}") {
                capture_output(true, "0\n")
            } else if args.iter().any(|arg| arg == "capture-pane") {
                self.output.clone()
            } else {
                capture_output(true, "")
            };
            Ok(output)
        }

        async fn run_with_stdin(
            &self,
            program: &Path,
            args: &[OsString],
            cwd: Option<&Path>,
            _stdin: &[u8],
        ) -> std::io::Result<CommandOutput> {
            self.run(program, args, cwd).await
        }
    }

    fn capture_output(success: bool, stdout: &str) -> CommandOutput {
        CommandOutput {
            success,
            code: success.then_some(0).or(Some(1)),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    fn tmux_pane(server_state: &super::ServerState, run_id: &str, slot_id: u8, output: CommandOutput) {
        const SESSION_NAME: &str = "pane-delivery-test";
        server_state
            .worker_registry
            .register_tmux_run_slot(run_id, slot_id, SESSION_NAME);
        *server_state.pane.delivery_tmux_override.write().unwrap() = Some(
            Tmux::with_runner_and_socket(
                "/usr/bin/tmux",
                Arc::new(CaptureRunner { output }),
                boss_tmux::TEST_SOCKET_PATH,
            )
            .unwrap(),
        );
    }

    fn tmux_pane_with_identity(server_state: &super::ServerState, run_id: &str, slot_id: u8, output: CommandOutput) {
        tmux_pane(server_state, run_id, slot_id, output);
        register_tmux_identity_for_test(server_state, run_id, "pane-delivery-test", "pane-delivery-test-token");
    }

    /// Write `bytes` to a fresh tempfile and return `(handle, path)`. The
    /// handle must be kept alive for the file to survive; the `String`
    /// path is what `transcript_shows_text` takes.
    fn transcript_with(bytes: &[u8]) -> (tempfile::NamedTempFile, String) {
        let mut file = tempfile::NamedTempFile::new().expect("create tempfile");
        file.write_all(bytes).expect("write transcript bytes");
        file.flush().expect("flush transcript");
        let path = file.path().to_str().expect("utf-8 tempfile path").to_owned();
        (file, path)
    }

    #[test]
    fn normalize_ws_collapses_whitespace_runs_to_single_spaces() {
        assert_eq!(normalize_ws("chore   update\t\tnotice"), "chore update notice");
    }

    #[test]
    fn normalize_ws_collapses_newlines_and_trims_ends() {
        assert_eq!(
            normalize_ws("  \n  first line\n\n  second line  \n"),
            "first line second line"
        );
    }

    #[test]
    fn normalize_ws_empty_input_is_empty() {
        assert_eq!(normalize_ws(""), "");
    }

    #[test]
    fn normalize_ws_whitespace_only_input_is_empty() {
        assert_eq!(normalize_ws("  \n\t  \r\n "), "");
    }

    #[tokio::test]
    async fn transcript_shows_text_false_when_file_missing() {
        // A path that was never created — File::open fails, so the
        // scan reports "not confirmed" rather than panicking.
        let missing = tempfile::NamedTempFile::new().unwrap();
        let path = missing.path().to_str().unwrap().to_owned();
        drop(missing); // remove the file so the path no longer exists
        assert!(!transcript_shows_text(&path, 0, "anything").await);
    }

    #[tokio::test]
    async fn transcript_shows_text_false_when_length_at_or_below_offset() {
        let body = b"prompt text recorded here";
        let (_f, path) = transcript_with(body);
        // offset exactly at EOF: nothing new to scan.
        assert!(!transcript_shows_text(&path, body.len() as u64, "prompt").await);
        // offset past EOF: same, guarded by the `<= offset_bytes` check.
        assert!(!transcript_shows_text(&path, body.len() as u64 + 100, "prompt").await);
    }

    #[tokio::test]
    async fn transcript_shows_text_only_scans_bytes_past_offset() {
        // "SECRET" lives entirely before the offset; the injected text
        // "injected message" lives after it. The scan must ignore the
        // pre-offset region and only match content written since the
        // injection snapshot was taken.
        let prefix = b"SECRET before the offset ";
        let suffix = b"injected message after the offset";
        let mut body = Vec::new();
        body.extend_from_slice(prefix);
        body.extend_from_slice(suffix);
        let (_f, path) = transcript_with(&body);

        let offset = prefix.len() as u64;
        // Pre-offset text is invisible to the scan.
        assert!(!transcript_shows_text(&path, offset, "SECRET").await);
        // Post-offset text is found.
        assert!(transcript_shows_text(&path, offset, "injected message").await);
    }

    #[tokio::test]
    async fn transcript_shows_text_matches_across_whitespace_reflow() {
        // The transcript records the prompt on a single line with
        // collapsed spacing; the needle we search with is the original
        // multi-line chore-update text. Normalized comparison bridges
        // the difference so reflow doesn't produce a false "unconfirmed".
        let (_f, path) = transcript_with(b"...before... please update the spec now ...after...");
        let needle = "please   update\nthe   spec\n\nnow";
        assert!(transcript_shows_text(&path, 0, needle).await);
    }

    #[tokio::test]
    async fn transcript_shows_text_matches_json_escaped_newlines() {
        // Interrupting probes write `NOTICE\n\n{text}`. JSONL stores that
        // as the two-character sequence `\n`, which is not whitespace, so a
        // raw substring scan after normalize_ws misses it. The unescape
        // step is what makes the fallback actually confirm those writes.
        let body = br#"{"type":"user","message":"[interrupt] cut short.\n\nre-read the spec"}"#;
        let (_f, path) = transcript_with(body);
        let needle = "[interrupt] cut short.\n\nre-read the spec";
        assert!(
            transcript_shows_text(&path, 0, needle).await,
            "JSON-escaped newlines in the transcript must not hide a multi-line injection"
        );
    }

    #[tokio::test]
    async fn transcript_shows_text_false_for_empty_or_whitespace_needle() {
        // A non-empty chunk must not be "confirmed" by an empty needle —
        // normalized, both the empty string and a whitespace-only string
        // reduce to "" and are rejected before the substring check.
        let (_f, path) = transcript_with(b"a non-empty transcript chunk");
        assert!(!transcript_shows_text(&path, 0, "").await);
        assert!(!transcript_shows_text(&path, 0, "   \n\t ").await);
    }

    #[tokio::test]
    async fn transcript_shows_text_false_on_invalid_utf8_chunk() {
        // A partial/corrupt multibyte sequence in the new chunk makes
        // String::from_utf8 fail; the scan reports "not confirmed"
        // rather than erroring or matching arbitrarily.
        let (_f, path) = transcript_with(&[0xff, 0xfe, 0x00, 0x9f]);
        assert!(!transcript_shows_text(&path, 0, "anything").await);
    }

    #[tokio::test]
    async fn pane_capture_echo_is_detected_without_a_hook_or_transcript() {
        let (server_state, _dir) = test_server_state();
        let run_id = "pane-capture";
        register_idle_worker(&server_state, run_id, 41);
        tmux_pane(
            &server_state,
            run_id,
            41,
            capture_output(true, "prompt\ninjected text\n"),
        );

        assert!(server_state.pane_shows_injected_text(run_id, "injected text").await);
    }

    #[tokio::test]
    async fn parked_pane_echo_is_not_promoted_to_consumption_confirmation() {
        let (server_state, _dir) = test_server_state();
        let run_id = register_idle_worker_with_driver(&server_state, 44, None);
        tmux_pane_with_identity(&server_state, &run_id, 44, capture_output(true, "injected text"));

        let outcome = server_state
            .inject_pane_text_verified(
                PaneInjectRequest::builder()
                    .run_id(&run_id)
                    .slot_id(44)
                    .text("injected text")
                    .offset_bytes(0)
                    .verify_timeout(Duration::from_secs(1))
                    .posture(PaneInputPosture::Parked)
                    .build(),
            )
            .await;
        assert!(matches!(outcome, PaneInjectOutcome::PaneEcho));
    }

    #[tokio::test]
    async fn mid_turn_injection_ignores_a_pane_echo_and_remains_buffered() {
        let (server_state, _dir) = test_server_state();
        let run_id = register_idle_worker_with_driver(&server_state, 45, None);
        tmux_pane_with_identity(&server_state, &run_id, 45, capture_output(true, "injected text"));

        let outcome = server_state
            .inject_pane_text_verified(
                PaneInjectRequest::builder()
                    .run_id(&run_id)
                    .slot_id(45)
                    .text("injected text")
                    .offset_bytes(0)
                    .verify_timeout(Duration::from_millis(80))
                    .posture(PaneInputPosture::MidTurnBuffered)
                    .build(),
            )
            .await;
        assert!(matches!(outcome, PaneInjectOutcome::Buffered));
    }

    #[tokio::test]
    async fn mid_turn_injection_is_confirmed_when_the_hook_fires() {
        let (server_state, _dir) = test_server_state();
        let run_id = register_idle_worker_with_driver(&server_state, 46, None);
        tmux_pane_with_identity(&server_state, &run_id, 46, capture_output(true, "injected text"));

        let inject = {
            let server_state = Arc::clone(&server_state);
            let run_id_for_inject = run_id.clone();
            tokio::spawn(async move {
                server_state
                    .inject_pane_text_verified(
                        PaneInjectRequest::builder()
                            .run_id(&run_id_for_inject)
                            .slot_id(46)
                            .text("injected text")
                            .offset_bytes(0)
                            .verify_timeout(Duration::from_secs(1))
                            .posture(PaneInputPosture::MidTurnBuffered)
                            .build(),
                    )
                    .await
            })
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            server_state.resolve_delivery_waiter(&run_id, "injected text", None);
            if inject.is_finished() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "mid-turn injection never finished after resolving the delivery waiter"
            );
            tokio::task::yield_now().await;
        }
        let outcome = inject.await.expect("inject task");
        assert!(matches!(outcome, PaneInjectOutcome::Confirmed));
    }

    #[tokio::test]
    async fn pane_capture_fails_closed_without_a_tmux_session_or_on_bad_capture() {
        let (server_state, _dir) = test_server_state();
        register_idle_worker(&server_state, "no-session", 42);
        assert!(
            !server_state
                .pane_shows_injected_text("no-session", "injected text")
                .await
        );

        let run_id = "capture-error";
        register_idle_worker(&server_state, run_id, 43);
        tmux_pane(&server_state, run_id, 43, capture_output(false, "injected text"));
        assert!(!server_state.pane_shows_injected_text(run_id, "injected text").await);

        tmux_pane(&server_state, run_id, 43, capture_output(true, "   \n"));
        assert!(!server_state.pane_shows_injected_text(run_id, "injected text").await);
    }

    const RAW_KIRO_TEXT: &str = "Review follow-up\r\n\t\u{1b}[31mFAILED\u{1b}[0m //tools:foo\r\n";

    #[tokio::test]
    async fn awaiting_turn_text_records_the_prepared_form() {
        let (server_state, _dir) = test_server_state();
        let run_id = register_idle_worker_with_driver(&server_state, 49, Some("kiro"));
        let prepared = server_state.prepared_pane_text(&run_id, RAW_KIRO_TEXT);
        assert_ne!(prepared, RAW_KIRO_TEXT);
        let probe = server_state.queue_probe(run_id.clone(), RAW_KIRO_TEXT.to_owned(), false);
        server_state.try_reserve_probe_for_delivery(&run_id, None, 0).unwrap();
        server_state.mark_in_flight_probe_awaiting_turn_start(&run_id, &probe, RAW_KIRO_TEXT);
        let recorded = server_state
            .pane
            .in_flight_probes
            .lock()
            .unwrap()
            .get(&run_id)
            .and_then(|entry| entry.awaiting_turn_text.clone());
        assert_eq!(recorded.as_deref(), Some(prepared.as_str()));
    }
}
