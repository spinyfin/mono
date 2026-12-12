# Kiro network turn recovery

On 2026-12-12, an interactive Kiro worker printed `Kiro cannot reach the network. Check your connection and try again.`, followed by `▸ Credits: turn 6.01 • session 6.01 | Time: 55m 49s`, and returned to `> ask a question or describe a task`. The process stayed alive. Typing `try again` continued the existing session and its interrupted tests.

The reported incident supplies terminal evidence, not a captured native error record. No new live network outage was induced for this change. Tests of native error records are synthetic compatibility tests, not evidence that this particular outage emitted them.

## Signals and driver comparison

- Kiro's [`transcript.rs`](../../engine/driver/src/kiro/transcript.rs) already normalizes native `error` and `runError` payloads (including `data.message`) into flagged errors. [`KiroDriver::extract_error_from_transcript`](../../engine/driver/src/kiro.rs) reads only a trailing flagged error in the latest turn. The recovery sweep prefers those records when available. The interactive fallback in [`turn_failure.rs`](../../engine/driver/src/kiro/turn_failure.rs) requires the observed error, credit/time footer, and empty prompt together. Ordinary idle, quoted prose, and busy chrome do not qualify.
- Claude's [`extract_error_from_transcript` and `classify_error`](../../engine/driver/src/claude.rs) use [`transient-error`](../../engine/transient-error/src/lib.rs) to recognize trailing API errors and transport failures such as closed sockets, connection resets, DNS failures, and timeouts. [`transient_recovery.rs`](../../engine/core/src/transient_recovery.rs) nudges a live idle session first, then uses bounded transient requeue if continuation fails.
- Codex's [`extract_error_from_transcript`](../../engine/driver/src/codex.rs) currently returns `None`; its classifier handles provider limits and otherwise returns `Indeterminate`. Boss does not currently provide equivalent transcript-based network-turn recovery for Codex. Apparent client recovery should not be attributed to that engine path.

## Recovery

Network errors enter the same observation and native admission mechanism as the credit-rate recovery introduced in [mono#4698](https://github.com/spinyfin/mono/pull/4698). [`prepare_failed_turn_retry`](../../engine/driver/src/kiro/turn_end_recovery.rs) corroborates missing-Stop failures while retaining the existing session, admission fences, and persisted native-turn ledger. The persisted filenames retain their credit-recovery names for restart compatibility.

The network policy uses the existing retry policy's three delays: 30, 120, and 300 seconds, with 60 seconds after each delivery for continuation to appear. Sweeps may deliver later than the nominal deadline. Retrying the interrupted request is the connectivity probe; no unrelated endpoint or global driver hold is introduced. Attempts are persisted before delivery, including failed deliveries. A new turn alone does not reset the count. An admitted turn without another failure is allowed to keep running; assistant/tool progress establishes recovery. A new outage after recovery gets a fresh in-place retry budget.

After the third unsuccessful retry, the shared transient-failure path confirms teardown, preserves work, and creates a ready successor with the usual execution retry count and backoff. It does not classify a network outage as a quota refusal or change driver allocation. The execution retry cap still applies across successors.

Coverage lives in [`kiro_network_recovery_tests.rs`](../../engine/core/src/transient_recovery/tests/kiro_network_recovery_tests.rs), the shared credit-recovery tests (including ordinary idle), the driver's pane-parser tests, and the app's [`credit_recovery.rs`](../../engine/app/src/app/tests/probe_interrupt/credit_recovery.rs) integration tests, which exercise real Kiro admission with a simulated pane transport.
