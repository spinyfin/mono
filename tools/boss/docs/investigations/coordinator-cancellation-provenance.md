# Coordinator cancellation provenance

## Incident evidence and limits

The reported interruption on 2026-12-22 occurred between 15:28 and 15:32 CET. The supplied filtered engine/audit evidence records shutdown at 15:26:46, startup of 1.0.1560 at 15:26:47, interactive coordinator recovery/attach at 15:26:48.775754/.777166 with replay sequence 21164, and a separate generation's recovery/attach at 15:26:54.083777 with replay sequence 575. No subsequent engine shutdown/start was observed through 15:32:38. The cancellation at 15:28:37.035841 belonged to an unrelated worker teardown.

The screenshot's partial answer, cancelled boundary, Idle status and 93% context use establish the displayed outcome, not its initiator. The four coordinator-chat events supplied for that interval do not identify a Stop, adapter interruption or driver exit. Absence of such an event does not rule those paths out: the old service did not log cancellation requests or terminal responses. No live user state was accessed in this investigation. Neither context pressure, restart, nor the defect below is established as the cause of that incident.

## Traced paths

| Boundary                               | Behavior before this change                                                                                                                                                                                     | Existing evidence                                                                                                                        |
| -------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| macOS Stop buttons and Escape          | Composer/status Stop and the panel's Escape handler call `CoordinatorChatModel.requestStop()`, then the same `coordinator_chat` Cancel RPC. The model requires a connected, stoppable turn and no pending Stop. | No gesture provenance travels with the RPC. Do not equate receipt of a client Stop request with proof of a physical user gesture.        |
| Engine RPC                             | Only an app session may use the interactive chat RPC. Cancel calls `ChatService.cancel()`. The actor answers pending permissions as cancelled before writing `session/cancel`.                                  | Host wire journal contains the outgoing cancellation, but no service-level initiator event.                                              |
| Background coordinator                 | `cancel_engine_prompt(intent_id)` checks the tracked intent before cancelling active work.                                                                                                                      | The common actor cancellation path previously erased the distinction from client Stop.                                                   |
| Graceful engine shutdown               | `shutdown_coordinator_chat` flushes and detaches the service, leaving the agent host and coordinator running for adoption.                                                                                      | Engine lifecycle and attach/recovery logs; no `session/cancel` is sent by service shutdown.                                              |
| Generation replacement / host teardown | Intentional replacement owns its lifecycle separately; terminating the host closes the transport.                                                                                                               | Lifecycle/teardown events can be correlated with generation identity. Transport loss alone does not manufacture an ACP cancelled result. |
| Codex ACP                              | Client cancel requests a native turn interrupt. Request abort and session close have separate signals. A native `interrupted` turn also returns ACP `cancelled`, including when no client Stop was observed.    | Adapter stderr can report interrupt requests, but the ACP response previously collapsed these causes to one stop reason.                 |
| App-server failure                     | The native client rejects a pending completion wait on connection loss. The server preserves an already requested cancellation; otherwise a process/transport failure follows the error path.                   | The original terminal error or response remains authoritative.                                                                           |
| Correlation                            | Native completion waits use thread and turn ID; engine prompt responses use direction and JSON-RPC request ID. Stale/child completions cannot satisfy the current native wait.                                  | Those identities were not present together in engine terminal diagnostics.                                                               |

Relevant implementation: `app-macos/Sources/CoordinatorChat/`, `engine/app/src/app/coordinator_chat.rs`, `engine/coordinator-chat/src/service/actor.rs`, the pinned Codex adapter's `CodexAcpServer.ts` / `CodexAppServerClient.ts`, and `codex-agent-acp/boss.patch`.

## Confirmed reconnect defect

A failed Stop write was remembered only as `cancel_pending: bool`. On reconnect, the service replayed the journal and then sent `session/cancel` again, even if the original turn had ended and a new autonomous turn was running. A write whose delivery was uncertain could also be repeated after its cancellation had already appeared in the journal.

The regression uses the real chat actor and a controlled host socket with a private temporary generation. Its write hook fails the initial Stop, while the host journals the old prompt's completion and a new native turn before takeover. On the original implementation the test failed with two cancellation writes instead of one. The changed implementation passes: the new turn stays Working, and receives no stale Stop.

The pending action now retains session, prompt request, native turn, autonomous task identities and the last turn boundary. Replay must establish that the original work remains active and that no cancellation was journalled after the request. Otherwise the pending action is retired. A failed write is retried when the same unfinished turn still needs Stop. Prompt delivery, cancellation terminal status and partial output are unchanged; there is no automatic prompt retry or suppression of cancelled responses.

## Structured recurrence evidence

The default-on runtime flag `coordinator_turn_cancellation` controls the replay guard and engine diagnostic events for both interactive and background services. Disabling it restores the prior unscoped replay behavior and logging immediately, including for an already pending cancellation. Adapter response metadata remains additive.

The engine emits `coordinator_turn_lifecycle` and `coordinator_turn_terminal` observations:

- Request source: `client_stop` or `engine_prompt`; write success/uncertainty; cancellation observed on the wire; replay or retirement; service detach and host-link loss.
- Correlation: generation, session, JSON-RPC prompt request and native turn identities, wire sequence, whether an event matches the active request/turn, and whether it is replayed.
- Terminal facts: a fixed-vocabulary outcome, numeric RPC error code, and whether a wire cancellation was observed.
- Adapter facts: optional booleans for client cancel, request abort and session closing, plus the native turn ID. All false means no such adapter signal was observed; it does not identify who interrupted Codex. Missing fields mean unknown, including older adapters.

Join the two event families by generation and wire sequence, then compare the request and native turn IDs. A native interruption without a correlated cancellation request remains unattributed. Do not infer intent from a cancelled status or from missing historical logs.

The new diagnostics never copy prompts, transcript chunks, tool arguments, raw errors, arbitrary metadata or secrets. Identities are credential-redacted, length-bounded and restricted to identifier characters; statuses and sources use fixed vocabularies. The adapter adds only turn identity and boolean observations to its existing terminal response, plus native completion status to lifecycle updates.

## Validation

- The original service failed the isolated stale-Stop regression: two writes, expected one. The fixed service passes it, including a separate test that switches the runtime gate off during the failed write and observes legacy replay.
- Service tests cover failed writes with and without a journalled cancellation, partial output after unrequested cancellation or transport error, and replay preserving terminal items. Existing Stop/permission/steering tests remain enabled.
- Reducer tests check stale prompt and native turn events, exact request identity, optional adapter observations, fixed status vocabulary and credential/content rejection.
- The compiled adapter tests drive the shipped Stop/request-abort logic, session-close and native-cancellation observations, real native completion correlation, and connection-loss rejection without credentials or network model calls. The existing real prompt crash test still requires an error.
- These are isolated service/host and adapter boundary reproductions, not a reconstruction of the user's conversation or proof of the original incident's initiator. No production engine or app was launched.
