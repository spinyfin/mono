# Client gRPC Traffic Limits Calibration

- **Date:** 2026-12-24
- **Status:** Calibrated baseline enforced behind default-on `client_api_limits`
- **Related design:** [`../designs/engine-as-a-service-networked-engine-api-with-a-remote-coordinator-chat.md`](../designs/engine-as-a-service-networked-engine-api-with-a-remote-coordinator-chat.md)
- **Prior board measurements:** [`hub-invalidation-measurement-2026-10-22.md`](hub-invalidation-measurement-2026-10-22.md), [`../board-invalidation-routing.md`](../board-invalidation-routing.md), [`../work-tree-scale-measurement.md`](../work-tree-scale-measurement.md)
- **Reproducible benchmark:** `bazel test //tools/boss/engine/client-grpc:limits_calibration_test --test_output=all --test_arg=--nocapture`

## Summary of Calibrated Bounds

Transport bounds (`M_frame`, `B_stream`, `T_keepalive`) below are outputs of live `ClientServer` measurements, synthetic protobuf sizing, or existing engine constants. `N_ring` uses a modeled stand-in in `BoardService`; re-derive it from measured live board traffic before treating it as calibrated. `T_idle` is a **provisional guess**, not a measured output: secondary-coordinator RSS and real mobile inter-turn idle gaps still need to be collected on a real host and used to re-derive it (§5). Transport bounds and secondary idle reaping are gated behind the default-on `client_api_limits` runtime kill switch (`bossctl flags set client_api_limits false`).

| Parameter                                    |                        Calibrated value | `tonic 0.12.3` / prior default        | Governing peak / basis                                                                                                                                                         |                                                                                                     Margin |
| :------------------------------------------- | --------------------------------------: | :------------------------------------ | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------: |
| `M_frame` (max decode/encode bytes)          |             **32 MiB** (`33,554,432` B) | `4 MiB` decode / `usize::MAX` encode  | **Synthetic sizing:** 8-image `SendMessageRequest` at engine `MAX_TOTAL_BYTES` (`15,016,717` B); **synthetic sizing:** extreme 500-item `ConversationSnapshot` (`1,897,799` B) | **2.23×** max image send, **17.7×** extreme chat snapshot, **79.8×** extreme 1,500-card navigator snapshot |
| `B_stream` (per-stream outbound buffer)      |                        **1,024 frames** | Unbounded direct `async_stream`       | 64-frame live reconnect replay (60 tool calls + 100 deltas); matches `ChatService::PUSH_CHANNEL_CAPACITY = 1024`                                                               |                                **16×** measured reconnect replay, **128 s** at max 8 deltas/s publish rate |
| `T_keepalive` / `T_keepalive_timeout`        |                         **30 s / 20 s** | `None` (disabled) / `20 s` (inactive) | Tailscale / CGNAT idle mapping timeouts (≥60–120 s) and mobile Wi-Fi→cellular handoff detection                                                                                |                                 **50 s** worst-case dead-peer detection; **2–4×** below 60–120 s NAT cliff |
| `N_ring` (Navigator delta ring, per product) |                     **4,096 revisions** | Implemented (`BoardService`); modeled | **Modeled** 64-worker 15 min: 257 steady-state + up to 960 uncoalesced PR-poll sweep pushes (`1,217` total); re-measurement from live board traffic still outstanding          |                     **15.9×** modeled steady-state 15 min, **3.4×** extreme uncoalesced 64-PR 15 min burst |
| `T_idle` (secondary `device:<id>` idle reap) | **60 min** (`3,600 s`, **provisional**) | No automatic idle reap                | Provisional heuristic: `COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD` = 15 min and assumed 10–30 min CI/review waits; secondary RSS and real mobile inter-turn gaps are unmeasured  |                                                               **Unmeasured**; re-derive from §5 field data |

> **Kill-switch behavior (`client_api_limits`):**
>
> - **ON (default):** Enforces `M_frame`, `B_stream` (on live pushes only; finite catch-up replays use backpressure), `T_keepalive` / `T_keepalive_timeout`, and secondary-instance idle reaping at `T_idle` (never reaping `main`).
> - **OFF (`bossctl flags set client_api_limits false`):** All limits revert live with no engine restart. `ClientServer` observes the flag change, immediately starts a replacement `tonic::transport::Server` generation with `tonic 0.12.3` library defaults (`4 MiB` decode, `usize::MAX` encode, no server PINGs) so new accepts continue without waiting for old connections, and drains the retiring generation in the background (force-closing remaining connections after a 5 s grace deadline via `CancelableConnection`). `B_stream` shedding and secondary idle reaping stop immediately (tracked idle windows are cleared so re-enabling starts fresh), and `buffered_stream_with_shutdown` checks shutdown while backpressured so retiring streams terminate cleanly.

## 1. Measurement Methodology and Boundary

No live production state (`~/Library/Application Support/Boss/` is off-limits to workers), paired iPhone cellular session, or live `claude-agent-acp` / `codex-agent-acp` subprocess was accessed for this calibration. Instead, measurements combine three reproducible sources:

1. **In-process protobuf sizing and live gRPC benchmark** (`tools/boss/engine/client-grpc/tests/limits_calibration_test.rs`): combines **synthetic sizing** (encoding constructed `boss-protocol-client::v1` messages with `prost::Message::encoded_len()`) with **live end-to-end chat measurements** through real `ClientServer` → `CoordinatorService` → `ChatService` → `MockHost` streams over Unix sockets (cold start, reconnect replay, >1,024-frame catch-up replay, near-limit 8-image `15,000,359`-byte `SendMessage`, multi-subagent burst, and live flag reload under a stalled subscriber).
2. **Prior engine scale and invalidation investigation** (`hub-invalidation-measurement-2026-10-22.md`, `board-invalidation-routing.md`, and `work-tree-scale-measurement.md`): **board traffic not yet re-measured** — `BoardService` uses the modeled 4,096 default, while the `17.1 invalidations/min` steady-state 64-worker figure in `hub-invalidation-measurement-2026-10-22.md` §5 is a **modeled estimate** derived from stated per-execution lifecycle assumptions, not a live board arrival-count measurement. Re-derive `N_ring` from measured live board invalidation traffic, including full-board bursts and a 5-minute offline interval (design Entry 8).
3. **Inspected library and engine source constants** (`tonic 0.12.3` codec/transport defaults, `coordinator-chat/src/images.rs` attachment caps, `coordinator-chat/src/service.rs` push channel capacity, and `coordinator-chat/src/service/push.rs` delta coalescing interval).

Metrics that require live post-deploy field telemetry (physical iPhone cellular/Tailscale NAT timeout behavior and multi-hour secondary ACP subprocess RSS / mobile inter-turn gap histograms) are explicitly called out in §6 with the exact commands to collect them.

## 2. Observed Measurements

Run on local macOS (`darwin_arm64`) via:

```sh
bazel test //tools/boss/engine/client-grpc:limits_calibration_test --test_output=all --test_arg=--nocapture
```

Raw output captured from `limits_calibration_test` (lines marked `[synthetic sizing]` are constructed protobuf `encoded_len()` measurements; lines marked `live_*` ran through `ClientServer` → `CoordinatorService` → `ChatService` → `MockHost`):

```text
# [synthetic sizing]
CAL conversation_snapshot label=typical_20_turns items=20 encoded_bytes=16697
CAL conversation_snapshot label=active_100_turns items=100 encoded_bytes=127779
CAL conversation_snapshot label=heavy_250_items_with_tool_output items=250 encoded_bytes=530264
CAL conversation_snapshot label=extreme_500_items_with_8k_tools items=500 encoded_bytes=1897799
CAL navigator_snapshot label=small_product_20_cards cards=20 encoded_bytes=5561
CAL navigator_snapshot label=busy_product_100_cards cards=100 encoded_bytes=27724
CAL navigator_snapshot label=large_product_500_cards cards=500 encoded_bytes=139698
CAL navigator_snapshot label=extreme_product_1500_cards cards=1500 encoded_bytes=420700
CAL navigator_delta cards=1 encoded_bytes=318
CAL navigator_delta cards=10 encoded_bytes=2827
CAL navigator_delta cards=64 encoded_bytes=18010
CAL navigator_delta cards=256 encoded_bytes=72405
CAL upload_chat_image_single_max raw_bytes=3750000 encoded_bytes=3750065
CAL send_message_8_images_max_total raw_image_bytes=15000000 text_bytes=16384 encoded_bytes=15016717
CAL chat_image_chunk_64kib encoded_bytes=65603

# [live ClientServer + ChatService + MockHost]
CAL live_cold_start_after_burst encoded_bytes=4441 elapsed_ms=362.40
CAL live_reconnect_replay frames=64 total_bytes=6521 elapsed_ms=0.31
CAL live_limits_on_cold_start_large items=1200 encoded_bytes=88693 elapsed_ms=124.54
CAL live_limits_on_large_replay frames=1204 total_bytes=129469 elapsed_ms=3.69
CAL live_limits_on_send_8_images encoded_bytes=15000359 elapsed_ms=856.86
CAL live_limits_on_image_subagent_snapshot encoded_bytes=6473
CAL live_limits_on_image_subagent_replay frames=89 total_bytes=9376
CAL tonic_default_decode_limit_error code=OutOfRange message=Error, decoded message length too large: found 4195375 bytes, the limit is: 4194304 bytes
```

### Critical finding against `tonic 0.12.3` defaults

Inspecting the pinned `tonic 0.12.3` crate source confirms:

- `DEFAULT_MAX_RECV_MESSAGE_SIZE = 4 * 1024 * 1024` (`4,194,304` B)
- `DEFAULT_MAX_SEND_MESSAGE_SIZE = usize::MAX` (unbounded server send)
- `http2_keepalive_interval = None` (no server-side HTTP/2 `PING`s)
- `DEFAULT_HTTP2_KEEPALIVE_TIMEOUT_SECS = 20` (inactive while interval is `None`)

Meanwhile, `tools/boss/engine/coordinator-chat/src/images.rs` permits:

- `MAX_BYTES = 3,750,000` B per image (fits under 4 MiB singly at `3,750,065` B encoded)
- `MAX_ATTACHMENTS = 8` images per send
- `MAX_TOTAL_BYTES = 15,000,000` B total raw images per send (`15,016,717` B encoded with 16 KiB text)

Therefore, under untouched `tonic 0.12.3` defaults, any `SendMessageRequest` attaching **two or more** large screenshots (or >4 MiB total) is rejected with `Code::OutOfRange` before reaching application validation.

## 3. Parameter Derivations

### 3.1 `M_frame` — Maximum gRPC Message Bytes: `32 MiB` (`33,554,432` B)

- **Inbound peak:** `15,016,717` B (**synthetic sizing**, `SendMessageRequest` with 8 inline images summing to `MAX_TOTAL_BYTES = 15,000,000` B + 16 KiB prompt text); live end-to-end 8-image `SendMessage` through `ClientServer` + `ChatService` + `MockHost` measured `15,000,359` B in `856.86 ms`.
- **Outbound peak:** `1,897,799` B (**synthetic sizing**, extreme 500-item `ConversationSnapshot` with 8 KiB tool outputs) and `420,700` B (**synthetic sizing**, extreme 1,500-card `NavigatorSnapshot`; note the legacy 29.9 MB `WorkTree` in `work-tree-scale-measurement.md` carries 7,585 done cards and 24 MB of descriptions, neither of which appears on `NavigatorCard`). Live 1,200-item `ConversationSnapshot` measured `88,693` B.
- **Choice:** `32 MiB` (`33,554,432` B), symmetric for decode and encode.
  - **2.23×** headroom above the engine's hard 15 MB image-send ceiling (which is already lower than the 64 MiB ACP host line limit).
  - **17.7×** headroom above an extreme 500-item chat snapshot.
  - **79.8×** headroom above an extreme 1,500-card navigator snapshot.
  - Replaces `tonic`'s unbounded `usize::MAX` server encode default with a finite memory ceiling.
- **Note on rejection code:** `tonic` returns `Code::OutOfRange` when a frame exceeds `max_decoding_message_size` / `max_encoding_message_size`. Clients treat oversized uploads as non-retryable and surface the size ceiling inline.

### 3.2 `B_stream` — Per-Stream Outbound Buffer Depth: `1,024` frames

- **Measured catch-up burst:** Reconnecting to `WatchConversation` after 60 tool calls + 100 streaming deltas delivered **64 frames** (`6,521` B) in `0.31 ms` (`CAL live_reconnect_replay`).
- **Live publish cadence:** `coordinator-chat/src/service/push.rs` coalesces streaming text at `DELTA_PUBLISH_INTERVAL = 125 ms` (≤8 deltas/s per active stream).
- **Upstream channel bound:** `ChatService::PUSH_CHANNEL_CAPACITY` in `coordinator-chat/src/service.rs` is **1,024**.
- **Choice:** `1,024` frames per `WatchConversation` stream.
  - **16×** the measured 64-frame reconnect replay.
  - **128 seconds** of maximum-rate continuous delta streaming before a stalled subscriber is shed.
  - Matches `ChatService::PUSH_CHANNEL_CAPACITY`, so the gRPC layer never sheds earlier than the engine's own chat push channel.
  - At ~1.5 KiB average frame (conservative vs. the 103 B/frame live replay average), worst-case memory is ~1.5 MiB per stalled stream.
- **Overflow and replay behavior:** Finite catch-up replays (snapshots and `replay_frames`) are chained directly ahead of the bounded live stream and delivered with natural gRPC/HTTP/2 backpressure, so a catch-up replay larger than `1,024` frames never triggers a `ResourceExhausted` reconnect loop on a healthy reader. Only live pushes pass through the `1,024`-frame shedding buffer: when a slow subscriber fills it, the producer terminates the stream with `Code::ResourceExhausted` so the client silently reopens from its last `(epoch_id, seq)` cursor. If the dropped item is a terminal `Err(status)` (for example device revocation or service shutdown), that status is preserved instead of being replaced with `ResourceExhausted`.
- **Other v1 streams:** `WatchEngineStatus` uses a `watch::Receiver<EngineStatus>` (always coalesced to depth 1). `GetChatImage` yields 64 KiB chunks lazily on pull (no background buffer).

### 3.3 `T_keepalive` / `T_keepalive_timeout` — HTTP/2 `PING`: `30 s` / `20 s`

- **Problem with default:** `tonic 0.12.3` disables server-side HTTP/2 keepalives (`interval = None`), so half-open sockets left behind by iPhone Wi-Fi↔cellular handoffs or dropped Tailscale DERP paths linger until OS TCP timeouts (hours).
- **Choice:** `http2_keepalive_interval = 30 s`, `http2_keepalive_timeout = 20 s` (matching `tonic`'s `DEFAULT_HTTP2_KEEPALIVE_TIMEOUT_SECS`).
  - Worst-case dead-peer detection: `30 s + 20 s = 50 s`.
  - Sends only 2 small PING frames per minute on quiet connections, preserving mobile battery/radio efficiency compared to the datacenter WAN worker config (`10 s` in `worker-macos.json5`, designed for a 30 s hub eviction deadline).
  - Keeps NAT/Tailscale mappings warm with **2–4× margin** below typical 60–120 s idle timeouts.

### 3.4 `N_ring` — Navigator Delta-Ring Capacity: `4,096` revisions per product

From `hub-invalidation-measurement-2026-10-22.md` §4–5 and `board-invalidation-routing.md`:

- **64-worker steady-state lifecycle rate (modeled estimate):** `17.1` invalidations/min (`~257` revisions over a **15-minute** mobile offline/tunnel drop), estimated from stated per-execution lifecycle assumptions in `hub-invalidation-measurement-2026-10-22.md` §5 rather than directly measured from a live invalidation replay fixture. `BoardService` now enforces this modeled 4,096 default, but re-measurement from live `BoardService` traffic (including full-board invalidation bursts and a 5-minute offline gap) is still outstanding; do not treat 4,096 as a live-calibrated board figure.
- **Merge-poller burst upper bound:** 1 sweep every 60 s across 64 open PRs moving on _every_ sweep for 15 straight minutes = `960` uncoalesced revisions (coalescing at 150 ms / 1 s reduces this substantially).
- **Combined 15-minute active-product ceiling (64 workers):** `257 + 960 = 1,217` revisions.
- **Choice:** `N_ring = 4,096` revisions per product (exported from `boss_client_grpc::limits::CALIBRATED.navigator_delta_ring_capacity` for `BoardService`).
  - **15.9×** steady-state 64-worker 15-minute window.
  - **3.4×** extreme uncoalesced 64-worker + 64-moving-PRs 15-minute burst.
  - **Memory cost:** **Synthetic sizing** of `NavigatorDelta` is `318 B` (1 card), `2,827 B` (10 cards), `18,010 B` (64 cards). At the `1.01–1.03` cards/patch average measured in `board-invalidation-routing.md`, a full 4,096-entry ring uses **~1.3 MiB per active product**.
- **Fallback:** Reconnects older than `N_ring` never error; `BoardService` emits an authoritative `SNAPSHOT` with `reset_reason = CURSOR_EXPIRED`.

### 3.5 `T_idle` — Secondary Coordinator Idle-Reap Window: `60 min` (`3,600 s`)

- **Constraints:**
  - `main` is **never** reaped by this timer.
  - `COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD` for `main` is `15 min` (`tools/boss/engine/app/src/app/coordinator_auto_upgrade.rs:18`).
  - Active mobile sessions commonly wait **10–30 minutes** for CI or PR reviews between replies; reaping at 15 min would force avoidable cold ACP/tmux respawns mid-conversation.
  - Secondary instances run only when live and quiescent (`is_live && has_session && !has_active_turn && queued_prompts == 0 && running_subagents == 0 && phase == Idle`) with an unchanged operator-message sequence (`last_operator_seq`); under the instance lock, the reaper re-checks `client_api_limits` and live watchers, verifies the generation and operator-message marker still match (the engine's own handoff turn is ignored), refuses freeze while watchers are attached, and calls `ChatService::freeze_if_quiescent()` before teardown.
  - The reaper preflights the DB record and tmux availability before freezing or detaching the live `ChatService`, so a preflight failure leaves the instance running and eligible for the next sweep (without delaying immediate authority revocation in `stop_coordinator_instance_locked`). If `kill_session_verified` still fails after detaching, the reaper drops the misleading `unfreeze()` call and inserts the instance into `pending_secondary_teardown` so subsequent sweeps retry tmux teardown (dropping the entry if the instance is re-ensured in the meantime).
  - **Handoff & reconnect behavior:** Before teardown the reaper asks the quiet session to write a fresh handoff; if no fresh handoff arrives, it leaves the session running rather than discarding its working context. An open `WatchConversation` also prevents reaping. A watch opened after a reap serves an idle state without spawning a session; `SendMessage` / `EnsureInstance` starts the next generation with the persisted handoff.
- **Choice:** `T_idle = 60 min` (`3,600 s`), **provisional and not measured**.
  - **4×** `main`'s auto-upgrade idle threshold.
  - **2×** an assumed 30-minute CI/review wait.
  - Reclaims forgotten overnight `device:<id>` ACP/tmux sessions only after the handoff succeeds, while keeping all reduced turns in `WorkDb` history so the next `SendMessage` or `EnsureInstance` transparently respawns with shared memory and that handoff.
  - Secondary ACP RSS and real `coordinator_history_turns` idle gaps have not been measured. The 60-minute value is a placeholder until the §5 field measurements are taken on a real host and the timeout is re-derived from them.

## 4. Verification Checklist

`tools/boss/engine/client-grpc/tests/limits_calibration_test.rs` verifies:

1. Synthetic cold-start snapshots (`ConversationSnapshot` up to 500 items, `NavigatorSnapshot` up to 1,500 cards) and max 8-image `SendMessageRequest` payloads satisfy explicit assertions against `M_frame` (`>17×`, `>70×`, and `>2×` headroom respectively).
2. Live `ClientServer` with `client_api_limits = true` accepts a `>4 MiB` `UploadChatImageRequest` past `tonic`'s decoder; toggling `client_api_limits` to `false` on the **already-running** server reloads it with no restart and rejects `>4 MiB` with `Code::OutOfRange`, and toggling back to `true` restores `M_frame`. A separate stalled-stream reload test (`flag_reload_accepts_new_connections_with_stalled_watch_stream`) holds a non-reading `WatchConversation` stream whose catch-up exceeds the HTTP/2 stream window across both `ON -> OFF` and `OFF -> ON` toggles and asserts new connections succeed promptly.
3. Live cold-start snapshot, reconnect catch-up bursts (including a `>1,024`-frame catch-up replay), and a near-limit 8-image (`15,000,359` B) `SendMessage` followed by a 4-subagent × 20-tool-call burst (`live_near_limit_images_and_subagent_burst_succeed_with_limits_enabled`) succeed through a running `ClientServer` with `client_api_limits = true` within explicit `M_frame` / `B_stream` margins and zero `ResourceExhausted` or `OutOfRange` errors.
4. A stalled slow subscriber overflowing a bounded `buffered_stream` terminates cleanly with `Code::ResourceExhausted` when `client_api_limits = true`, stops shedding immediately when flipped to `false`, and preserves terminal `Err(status)` values (such as `Unauthenticated`) when the buffer is full.

Unit and sweep tests in the focused `tools/boss/engine/coordinator-instances` crate verify:

5. `SecondaryIdleTracker` never reaps `main`, resets the idle window when activity advances or `generation_id` changes (even with identical initial counters), and clears tracked state on `clear()`.
6. `SecondaryIdleReaper` clears tracked entries and does not reap when `client_api_limits = false`, never tracks or reaps `main`, skips non-quiescent secondary instances with an active turn or an open `WatchConversation`, does not reap a replacement generation when a stale generation was tracked, writes a handoff before reaping a quiescent secondary past `T_idle`, leaves the session running when the handoff is not fresh, queues a failed `stop_instance` into pending teardown and retries it on the next sweep, drops a pending teardown entry when the instance is re-ensured, and does not reap when a due sweep's under-lock re-check sees the flag off, a replacement generation, or a busy `freeze_if_quiescent` result.

## 5. Post-Deploy Field Measurements Still Needed

Measurements were taken in an isolated sandbox without access to live Boss state, a paired iPhone over Tailscale, or live ACP subprocesses. The following items should be verified on a real host after deploy and used to adjust `T_keepalive` or `T_idle` if warranted:

1. **Secondary ACP coordinator RSS & startup latency (required to replace the provisional `T_idle`):**
   ```sh
   ps -o pid,rss,etime,args -p <secondary-pane-pid>
   ```
   Collect idle RSS across Claude Code (`claude-agent-acp`) and Codex (`codex-agent-acp`) secondary instances and compare against host RAM pressure.
2. **Real mobile inter-turn idle gaps (required to replace the provisional `T_idle`):**
   Inspect `coordinator_history_turns` timestamp deltas per `device:<id>` instance over 1–2 weeks of normal iPhone use to derive `T_idle` from the observed gap between active conversations and abandoned sessions. Until then 60 minutes remains a provisional heuristic, not a measured bound.
3. **Live Wi-Fi↔cellular handoff & Tailscale DERP keepalive behavior:**
   Confirm dead streams are detected within ~50 s (`30 s + 20 s`) and idle battery draw on iOS remains negligible; adjust `T_keepalive` only if real carrier CGNAT drops connections earlier than 30 s.
4. **`N_ring` from live `BoardService` traffic:** Re-derive `navigator_delta_ring_capacity` from measured live `BoardService` invalidation arrivals, including full-board bursts and a 5-minute offline/tunnel-drop interval. The 4,096 value in this document and shipped in `BoardService` is still a modeled stand-in with re-measurement outstanding, not a live board measurement.
