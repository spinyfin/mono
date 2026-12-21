# Runbook: Switching the Interactive Coordinator Between Claude and Codex

The interactive coordinator defaults to Claude. Codex is an opt-in interactive driver gated by two engine feature flags: `coordinator_native_chat` and `coordinator_codex` (default off).

Before enabling the owner opt-in, review the [integrated acceptance ledger](../designs/codex-coordinator-acceptance-ledger.md). Its isolated-engine scenarios and quiet app capture plan distinguish integrated evidence from direct adapter qualification. Leave the installed instance's flag off while acceptance remains unverified.

## Prerequisites

1. Native coordinator chat enabled: **Settings → Feature Flags → `coordinator_native_chat` = ON**.
2. Codex coordinator kill switch enabled: **Settings → Feature Flags → `coordinator_codex` = ON**.
3. Valid Codex login on the host (`codex login` in a terminal) so `~/.codex/auth.json` exists and passes auth-shape validation.
4. Packaged runtime binaries (`boss-agent-host`, qualified `codex-acp` `2.14.1-boss.2` or the compatible `2.14.1-boss.1`, and `codex-cli`) present in the Boss bundle.

## Switching Drivers (Claude ↔ Codex)

1. Open **Settings → Workers → Interactive Coordinator**.
2. Change **Driver** to **Codex** (or back to **Claude**).
   - Changing settings only stages the selection; it never kills or interrupts a running coordinator session.
   - Claude (`coordinator.model`, `coordinator.effort`) and Codex (`coordinator.codex_model`, `coordinator.codex_effort`) preferences are stored independently and preserved across switches.
   - `BOSS_COORDINATOR_MODEL` applies only when Claude is the effective driver.
3. Optionally adjust the provider-specific **Model** and **Effort** pickers.
4. Confirm the staged change via **Switch Driver…** (or the main-window confirmation dialog):
   - **Normal switch:** Boss runs non-destructive preflight on the target driver, asks the running coordinator for a fresh handoff, waits for the handoff write and turn end, then replaces the session (calling `session/close` and adopting any OAuth refresh when retiring Codex).
   - **Quota-escape switch ("Switch now without fresh handoff"):** Use when the current provider's quota is exhausted or unresponsive. Boss makes **zero model calls** to the outgoing session, keeps the stored handoff untouched (even if stale, missing, or unreadable), returns queued unsent messages to the composer, preserves composer drafts and staged attachments, and injects a fail-closed redacted, nonce-fenced recent conversation excerpt plus a read-only (`0400`) sanitized transcript under `.boss/` into the incoming session's start brief.

## Handling Failures

### Preflight failure before switch

If Codex auth is missing, `AGENTS.md` is missing, `coordinator_codex` is off, or a packaged binary is unavailable, preflight fails before disturbing the running session. The existing coordinator stays live and untouched. Run `codex login` (or fix the reported error) and retry.

### Normal switch handoff timeout

If the outgoing coordinator cannot write a fresh handoff before the grace window expires, Boss leaves the running session intact and surfaces the delivery-failure banner. You can either **Keep session** or choose **Reset anyway (no fresh handoff)** to complete the switch with zero further model calls to the outgoing provider.

### Codex handoff write shows a permission card or a here-document error

A Codex coordinator writes its handoff with `boss handoff write --authorization <credential> --text '...'`, the form the engine names beside the credential. If a session instead used a heredoc or pipe, Codex ran it in the read-only sandbox: zsh fails with `can't create temp file for here document`, and a retry asks for approval with the handoff on the card. Decline the card; the session should rewrite with the `--text` form. If the inline form itself misbehaves, turn off `codex_coordinator_inline_handoff_write` (default on) to make the engine name the stdin form again. See [Codex write form](../coordinator-session-handoff.md#codex-write-form).

### Target startup failure after teardown

If the outgoing session was torn down and the incoming Codex session fails during ACP initialization (for example expired OAuth or adapter rejection):

- The coordinator chat panel shows the failure card with **Retry**, **Return to Claude**, and **Switch to terminal coordinator**.
- Both `coordinator.handoff` and the sanitized `switch-recovery.json` artifact (keyed to the outgoing session's spawn token) are retained on disk; Boss does not loop automatic fallback.
- To complete sign-in and continue on Codex: run `codex login` in a terminal, then click **Retry**.
- To go back to Claude with retained continuity: click **Return to Claude** (sets `coordinator.driver = claude` and launches Claude with the retained handoff and recovery context).

## Emergency Rollback (Kill Switch)

To immediately disable Codex routing without losing saved Codex preferences:

1. Toggle **Settings → Feature Flags → `coordinator_codex` = OFF** (or unset it via `bossctl flags`).
2. Any currently running Codex session stays alive until you confirm replacement or it exits; it is not killed mid-turn.
3. Desired identity immediately reverts to Claude (`restart_pending` becomes true if Codex is still running), and any failed Codex startup or subsequent reset launches Claude automatically.
4. Saved `coordinator.codex_model` and `coordinator.codex_effort` settings remain intact for when `coordinator_codex` is re-enabled.
