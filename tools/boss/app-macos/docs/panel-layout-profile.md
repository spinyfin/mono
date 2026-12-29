# Chat and Agents layout profile

The running Chat agent elapsed-time labels can repeatedly reschedule the entire Chat hosting view while a coordinator response streams. Replacing their periodic `TimelineView` with a shared one-second clock removes that interaction. The transcript, hover handlers, spinner, streaming updates and scroll-following behavior are unchanged.

`coordinator_chat_agent_status_clock` is an engine feature flag, listed by `bossctl flags`, default **ON**. Turning it off restores the original `TimelineView` in already-open Chat panels and worker conversation panes, whose running subagent rows use the same clock. The replacement subscribes through a SwiftUI task, so leaving the hierarchy cancels the subscription. All mounted labels receive the same timer tick; separate row timers would stagger updates and add idle layout passes.

## Reproduction and attribution

The `panel-layout` component scene mounts the real `HostedCoordinatorChatPanel` and `WorkersDetailView` in their native hosting boundaries, side by side in a never-presented 1500 × 900 window. Chat is 580 points wide. The fixture has 566 transcript items, eleven markdown tables, four running Chat agents and fifty active worker states in Agents. Streaming adds one message. During every measured interval each fixture also receives a worker live-state update every 200 ms: one worker's status text, tool and activity change, and every fifth update drops a worker that the next one restores. The scene fails if those updates never re-render an Agents slot. It uses the existing disconnected idle fixture; no installed app, production engine, live terminal process or desktop pointer is involved.

Each capture settles for five seconds, then measures one of these inputs:

- `idle`: forty run-loop intervals, nominally five seconds total.
- `streaming`: forty identical text deltas, one per 125 ms interval, with normal follow behavior.
- `pointer`: 300 mouse-move events, nominally 60 Hz, traversing both panels. Each event performs native hit-testing and is delivered to the hit view and window. The scene fails if Chat receives no native hit tests.

Actual elapsed time is reported: input processing adds to those nominal intervals. Main-thread CPU uses the existing Mach thread CPU clock, not wall time or runnable samples. Panel counters count actual `AppIdleHostingView.layout()` invocations, not forced harness layouts or every internal SwiftUI layout operation. Frame changes, layout requests, per-panel CPU durations and hit-test counts are recorded without publishing observable state.

Invalidation stacks are captured in a separate two-second interval after the timed measurement, with at most 128 raw stacks per panel and symbolication afterward. The dominant repeated Chat request path was `NSHostingView.requestUpdate(after:)` through transaction animation listeners. Genuine streaming transactions, scroll mutations and markdown inline-style updates also appeared. The repeated passes occurred with no panel frame changes and no reevaluation of the outer agent row body.

Controlled optimized runs before the clock replacement distinguished the trigger from the work it caused. These runs delivered no worker updates, so their zero Agents layout passes say nothing about Agents under load; the comparison below does.

| Input                                              | Chat layout passes | Main-thread CPU, ms |
| -------------------------------------------------- | -----------------: | ------------------: |
| Streaming with running agent labels                |              2,125 |               2,056 |
| Streaming without running agent labels             |                 93 |               1,732 |
| Stationary streaming text, running labels retained |                  6 |                  89 |
| Stationary text without running labels             |                  0 |                   4 |
| Streaming with scroll-following paused             |              1,273 |               1,972 |

These controls isolate an interaction between streaming and the agent label timelines. They do not justify removing agent rows, stopping follow behavior or slowing updates. Keeping the spinner and replacing only the clock avoids that interaction. SwiftUI's internal scheduling implementation is not observable in full, so the stack attribution and controlled replacement are the evidence for this conclusion.

## Before and after

Measured on 2026-12-28 on the same Mac14,6 / Apple M2 Max, macOS 27.3.1, using the same optimized binary and unchanged Bazel caches. Three intervals per case and implementation, with before/after order reversed in the middle repeat, and worker updates delivered throughout. No sampling process ran during these intervals. The machine was shared and busy (one-minute load average 17 to 37 on 12 cores), which inflates CPU and elapsed time, so instructions retired (process-wide, and nearly independent of load) are reported alongside.

**Verdict: faster streaming, 729 ms less main-thread CPU per forty deltas (30%), 28% fewer instructions and 93% fewer Chat layout passes. Idle and pointer input show no measurable change.**

| Case      | Main-thread CPU ms, before → after | Instructions, millions, before → after | Chat passes, before → after | Agents passes | Elapsed seconds, before → after |
| --------- | ---------------------------------: | -------------------------------------: | --------------------------: | ------------: | ------------------------------: |
| Idle      |                          504 → 506 |                          2,723 → 2,774 |                       6 → 6 |       25 → 25 |                       5.2 → 6.0 |
| Streaming |                      2,394 → 1,665 |                        16,955 → 12,200 |                  1,425 → 95 |       25 → 25 |                       5.3 → 5.7 |
| Pointer   |                          985 → 905 |                          4,934 → 4,833 |                      11 → 7 |       25 → 25 |                       7.2 → 7.0 |

Entries are independent medians. Raw CPU milliseconds and Chat passes, in repeat order:

| Case      | Before CPU ms       | After CPU ms        | Before passes     | After passes |
| --------- | ------------------- | ------------------- | ----------------- | ------------ |
| Idle      | 833, 504, 487       | 506, 683, 456       | 31, 6, 5          | 6, 10, 6     |
| Streaming | 2,394, 2,378, 2,409 | 1,665, 2,046, 1,649 | 1,570, 381, 1,425 | 95, 95, 104  |
| Pointer   | 1,069, 985, 724     | 679, 1,060, 905     | 413, 11, 6        | 6, 12, 7     |

Only the streaming ranges are disjoint. Chat's median CPU inside `layout()` during streaming fell from 639 to 202 ms.

### Agents under worker updates

Each measured interval delivered 25 worker updates. Both implementations recorded 25 Agents layout passes (one interval recorded 26), 15 Agents body evaluations and 39 slot renders, so the clock replacement does not change Agents work. The separate two-second attribution interval (ten updates) recorded 10 Agents layout passes in each inspected run. Its invalidation causes were the same before and after:

- `NSHostingView.requestUpdate(after:)` from SwiftUI flushing a changed view graph, the largest group.
- Transactions started or continued when the grid model applies a new worker snapshot.
- The per-slot `@State` write of the run's live value.

### Pointer input

An earlier comparison without worker updates measured 263 → 324 ms of main-thread CPU for 300 pointer moves. The same condition (`--static-workers`) was repeated three times per implementation at load average 12 to 20:

|                        | Before              | After               |
| ---------------------- | ------------------- | ------------------- |
| Main-thread CPU ms     | 300, 309, 418       | 321, 365, 337       |
| Instructions, millions | 1,932, 1,919, 1,950 | 1,886, 2,033, 1,978 |

The medians differ by 28 ms (9%) in CPU and 2% in instructions, with overlapping ranges. The 23% increase did not reproduce, and these runs do not show added work from the new clock.

Two sampled runs per implementation (`--sample-output`, kept out of the timing results) looked for work outside `layout()`. Hit testing dominated busy main-thread samples in all four. Samples under the clock's own frames numbered one to three per run in both implementations. The one category that was larger with the new clock was SwiftUI's graph update in the run-loop transaction flush (33 and 142 samples, against 1 and 3). Those stacks contain no app frames, so the samples do not identify which write caused them. Chat `layout()` CPU was correspondingly lower (about 10 ms against about 50 ms), which is consistent with a graph update moving out of `layout()`; that reading is an inference. Sample counts include time a thread was runnable but preempted, and these runs were taken at load average 44 to 63, so they indicate where time goes and not how much.

All legacy intervals recorded zero replacement-clock callbacks, including those following a replacement fixture, so closing a fixture does not leave callbacks running in the next one.

## Repeat the measurement

Generate an alternating three-repeat plan, then use the optimized component harness. The two paths are in the same binary: `--legacy-agent-clocks` selects the original implementation. Normal Bazel caches remain enabled for both.

```python
import json

captures = []
for repeat in range(3):
    for state in ("idle", "streaming", "pointer"):
        for legacy in ((True, False) if repeat % 2 == 0 else (False, True)):
            version = "before" if legacy else "after"
            captures.append({
                "component": "panel-layout", "state": state,
                "appearance": "light", "after": 3,
                "arguments": ["--legacy-agent-clocks"] if legacy else [],
                "output": f"/tmp/panel-{repeat}-{version}-{state}.png",
            })
with open("/tmp/panel-layout-plan.json", "w") as output:
    json.dump({"timeoutSeconds": 600, "captures": captures}, output)
```

```sh
bazel run -c opt //tools/boss/app-macos:component_capture -- --plan /tmp/panel-layout-plan.json
```

Each `PANEL_LAYOUT_SAMPLE` JSON record contains metrics, bounded invalidation stacks, per-tick CPU and layout counts, and fixture size. Main-thread milliseconds are `main_cpu_percent * seconds * 10`. Missing work counters mean zero. `--without-active-agents`, `--static-stream` and `--pause-following` reproduce the controls, and `--static-workers` withholds the worker updates. `--sample-output=/tmp/panel.sample.txt` additionally samples the capture process itself; do not combine sampled runs with unsampled timing results.

For visual evidence, `--compare` renders both full panels twice, with the original clock on the left and the replacement on the right; use `size: "3020x930"`. It applies the same input to both fixtures. Its aggregated counters are **not** performance comparison data. Capture each of the three states using the harness's `--attach` option.

## Scope of the evidence

This headless fixture reproduces repeated streaming layout, not the entirety of an installed application's battery use. Synthetic motion exercises native traversal but cannot establish the exact cost of OS hover tracking in a visible window. Idle remains low in this fixture. The instrumentation is also available to existing isolated idle captures when `AppIdleMeasurement` is active; normal use does not collect stacks or CPU timings.

The regression tests keep two clocks synchronized during repeated parent updates, verify cancellation after unmounting and restart on a later mount, toggle the engine flag on an existing model, and check that the flag reaches a running subagent row in an open worker conversation. Run them with:

```sh
bazel test //tools/boss/app-macos:BossTestsCoordinatorChatFollow //tools/boss/engine/feature-flags:feature-flags_test --test_output=errors
```
