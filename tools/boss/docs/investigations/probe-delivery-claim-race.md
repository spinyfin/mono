# Interrupting probes claimed by a boundary dispatcher

An interrupting probe could become a buffered message without sending an interrupt. `handle_probe_run` queued the text, then awaited the transcript offset before reserving the probe for interrupting delivery. The pending queue retained its text and origin, but not the requested interrupt policy. A competing `PostToolUse`, `Stop`, or immediate dispatcher could reserve it first and use ordinary pane input. The interrupting path then reported that another dispatcher held the claim.

This reproduces the combination of a buffered first probe, no submission evidence, and later probes waiting for the run's single in-flight slot. It does not require a dropped Enter key. The pane test harness forces the boundary dispatcher to win the reservation and checks the resulting keystroke order and lifecycle evidence.

## Agy's input contract

The CLI measurements in [agy pane viability, Q5 and Q6](ghostty-agy-pane-viability.md#q5--does-esc-emit-stop-or-skip-it) distinguish the two operations:

- On agy 1.1.12 and 1.5.5, Enter during a turn accepted a queued message. Its `PreInvocation` followed the current turn's natural `Stop`.
- One Escape cancelled tool execution or generation in 0.29–0.84 seconds. The cancelled turn emitted no `Stop`; agy's private log recorded the cancellation instead.

The existing agy driver already declares one Escape and a recovery observer for that log. The defect was the shared dispatch path losing the interrupt policy before it selected the driver's plan. The regression uses the real driver contract with the recording pane runner; it does not start a live model session. Claude, Codex, and Grok exercise the same reservation race. Kiro exercises it through its native turn-boundary adapter.

## Delivery and failure evidence

Every pending probe now carries its interrupt policy. Whichever dispatcher claims it must follow that policy, including confirming the end of a busy turn before submitting. A worker already at its prompt needs no interrupt. Task-update notices retain their noninterrupting policy.

Buffered input is still in progress, not delivered. A matching prompt hook or transcript entry is required before recording consumption. The old turn's Stop alone does not prove that it answered a message queued during that turn.

Delivery has a five-minute deadline from acceptance, shared across drivers and retained across retries. This leaves room for the existing interrupt and submission-verification windows while bounding waits behind autonomous turns. A probe with no confirmed receipt becomes terminal `undeliverable`, with its reason in `probe-status`, a probe-topic notification, and a durable attention item. An active delivery operation is cancelled before its claim is released, and the next queued probe can proceed. Confirmed receipt is not expired while the worker is answering.

Expiry cannot retract text already accepted into a CLI queue. The failure record therefore warns that the text might arrive later and does not claim reissuing is safe.

The driver identities of the historical successful probes 4–7 were not available through the worker-facing interface. The production database was not inspected. The cross-driver conclusions above come from the repository's driver contracts and deterministic pane tests, rather than those historical records.
