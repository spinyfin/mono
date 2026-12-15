# Kiro error turns that never resumed

The December 14 incident reported `ClientThrottleError` / `THROTTLING` and `ClientNetworkError` followed by `turn_end: error` and an empty user record. The process remained alive until a hung-worker probe or stale-worker reap. These are separate from a permission relay timing out: an unanswered approval remains a hard failure and must not become a network retry.

## Recovery scheduling

The structured throttle matcher already accepted `ClientThrottleError` or `THROTTLING`, and the production nudger read `kiro_throttle_turn_recovery`. The flag was wired. However, `transient_recovery::spawn_loop` constructed `sleep(interval)` inside a `select!` that also received individual `TransientErrorIdle` events. Every event cancelled the sleep and constructed another 60-second sleep. On a busy engine, events for other workers could indefinitely postpone the full sweep. The comment claimed the opposite. Kiro's `displayError` records were not flagged API-error messages, so they depended on that periodic sweep.

The sweep now keeps one deadline across event reconciliations and gives a due sweep priority over queued events. A virtual-time regression continuously supplies ready events and verifies that the deadline still fires. `transient_recovery_sweep_deadline` defaults on; off restores the old event-relative delay.

This identifies a reproducible starvation mechanism consistent with the concurrent-worker incident. It does not establish the exact event arrival sequence in the historical engine: the incident supplied error signatures, not an event-bus trace.

## Error observation and native admission

Network recovery previously recognized flagged `error`/`runError` records and narrowly corroborated terminal UI. A `session_metadata` `displayError` with `errorType: ClientNetworkError` and message `A network error occurred` was neither a flagged error nor one of those recognized messages. The shared failed-turn reader now recognizes the structured network error type, correlates it with the latest error boundary, and ignores provider wording when classifying it. Later turns or model progress supersede the failure. Network recovery retains the existing 30/120/300-second retry policy and verifies a native turn start after delivery.

Throttle and network retry/cancellation reuse the native admission ledger. After a complete error boundary, an empty, unadmitted user placeholder can be acknowledged durably. Every admitted prompt must already have a settled turn; real pending prompt text, incomplete records, active turns, and admission mismatches remain closed. This closes the cancellation path that previously waited for Escape to consume a record that could never start a turn. Native turn attribution already ignores blank records in the normal mode; the regression also covers raw attribution, pending admissions, and the delivery kill switch.

The existing default-on `kiro_verified_resume` switch controls structured network observation and verified delivery. Disabling it retires a persisted structured network retry. The existing default-on `kiro_probe_delivery` switch controls the additional placeholder acknowledgement during retry and cancellation. `kiro_throttle_turn_recovery` continues to control throttle backoff and in-place resume. No reap timeout or driver allocation is changed. Exhausted retries retain the existing visible attention escalation.

## Observability and conditions

`Kiro turn recovery decision` logs a changed observation at info level: execution, detector switches, transcript availability, structured error fields, matched failure kind, and pending retry deadline. Network scheduling, throttle scheduling, verified native continuation, delivery failure, and placeholder acknowledgement have separate action logs. The bounded observation cache avoids repeating unchanged decisions on every sweep.

`bossctl conditions` previously read only the pre-start tracker, while the health banner also read durable post-start failure streaks. Both now use the same post-start snapshot and the engine's existing health-issue wording. The `driver_run_failure_streak` condition retains the failure count, affected work-item count, latest error, and success-driven clearing semantics. A separate `driver_rate_limited` condition exposes an active Kiro credit/request-rate refusal and retry window even without an adaptive concurrency cap. These same condition records appear in the engine health report and Settings; the existing banner is preserved.

Regression coverage includes structured-field classification, real native admission with a simulated terminal transport, a continuous-event recovery deadline, bounded retry exhaustion, and condition projection/clearing plus CLI text/JSON formatting. These fixtures do not induce a live provider outage or consume Kiro credits.
