# Chat and Agents layout profile

The running Chat agent elapsed-time labels can repeatedly reschedule the entire Chat hosting view while a coordinator response streams. Replacing their periodic `TimelineView` with a shared one-second clock removes that interaction. The transcript, hover handlers, spinner, streaming updates and scroll-following behavior are unchanged.

`coordinator_chat_agent_status_clock` is an engine feature flag, listed by `bossctl flags`, default **ON**. Turning it off restores the original `TimelineView` in already-open panels. The replacement subscribes through a SwiftUI task, so leaving the hierarchy cancels the subscription. All mounted labels receive the same timer tick; separate row timers would stagger updates and add idle layout passes.

## Reproduction and attribution

The `panel-layout` component scene mounts the real `HostedCoordinatorChatPanel` and `WorkersDetailView` in their native hosting boundaries, side by side in a never-presented 1500 × 900 window. Chat is 580 points wide. The fixture has 566 transcript items, eleven markdown tables, four running Chat agents and fifty active worker states in Agents. Streaming adds one message. It uses the existing disconnected idle fixture; no installed app, production engine, live terminal process or desktop pointer is involved.

Each capture settles for five seconds, then measures one of these inputs:

- `idle`: forty run-loop intervals, nominally five seconds total.
- `streaming`: forty identical text deltas, one per 125 ms interval, with normal follow behavior.
- `pointer`: 300 mouse-move events, nominally 60 Hz, traversing both panels. Each event performs native hit-testing and is delivered to the hit view and window. The scene fails if Chat receives no native hit tests.

Actual elapsed time is reported: input processing adds to those nominal intervals. Main-thread CPU uses the existing Mach thread CPU clock, not wall time or runnable samples. Panel counters count actual `AppIdleHostingView.layout()` invocations, not forced harness layouts or every internal SwiftUI layout operation. Frame changes, layout requests, per-panel CPU durations and hit-test counts are recorded without publishing observable state.

Invalidation stacks are captured in a separate two-second interval after the timed measurement, with at most 128 raw stacks per panel and symbolication afterward. The dominant repeated Chat request path was `NSHostingView.requestUpdate(after:)` through transaction animation listeners. Genuine streaming transactions, scroll mutations and markdown inline-style updates also appeared. The repeated passes occurred with no panel frame changes and no reevaluation of the outer agent row body. Agents recorded zero layout passes.

Controlled optimized runs before the clock replacement distinguished the trigger from the work it caused:

| Input                                              | Chat layout passes | Main-thread CPU, ms |
| -------------------------------------------------- | -----------------: | ------------------: |
| Streaming with running agent labels                |              2,125 |               2,056 |
| Streaming without running agent labels             |                 93 |               1,732 |
| Stationary streaming text, running labels retained |                  6 |                  89 |
| Stationary text without running labels             |                  0 |                   4 |
| Streaming with scroll-following paused             |              1,273 |               1,972 |

These controls isolate an interaction between streaming and the agent label timelines. They do not justify removing agent rows, stopping follow behavior or slowing updates. Keeping the spinner and replacing only the clock avoids that interaction. SwiftUI's internal scheduling implementation is not observable in full, so the stack attribution and controlled replacement are the evidence for this conclusion.

## Before and after

Measured on 2026-12-28 on the same Mac14,6 / Apple M2 Max, macOS 27.3.1, using the same optimized binary and unchanged Bazel caches. Three intervals per case and implementation, with before/after order reversed in the middle repeat. Both versions include the same instrumentation. No sampling process ran during these intervals.

**Verdict: faster streaming — 808.7 ms less main-thread CPU per forty deltas (39.5%), and 1,690 fewer Chat layout passes (94.2%). Pointer-only CPU increased 60.8 ms per 300 moves (23.1%); idle ranges overlap.**

| Case      | Main-thread CPU ms, before → after | Chat passes, before → after | Agents passes | Elapsed seconds, before → after | Main-thread share of one core, before → after |
| --------- | ---------------------------------: | --------------------------: | ------------: | ------------------------------: | --------------------------------------------: |
| Idle      |                        67.2 → 56.9 |                       5 → 5 |         0 → 0 |                   5.126 → 5.166 |                                 1.31% → 1.10% |
| Streaming |                  2,046.1 → 1,237.4 |                 1,795 → 105 |         0 → 0 |                   5.126 → 5.146 |                               39.99% → 24.04% |
| Pointer   |                      263.3 → 324.1 |                       6 → 7 |         0 → 0 |                   6.237 → 6.228 |                                 4.21% → 5.16% |

Entries are independent medians. Raw CPU milliseconds and Chat passes, in repeat order:

| Case      | Before CPU ms             | After CPU ms              | Before passes       | After passes  |
| --------- | ------------------------- | ------------------------- | ------------------- | ------------- |
| Idle      | 45.2, 67.2, 70.4          | 49.3, 56.9, 81.4          | 5, 5, 5             | 5, 5, 6       |
| Streaming | 2,091.1, 2,046.1, 2,026.6 | 1,237.4, 1,254.5, 1,219.3 | 1,825, 1,795, 1,587 | 106, 104, 105 |
| Pointer   | 273.1, 257.4, 263.3       | 284.6, 324.1, 324.5       | 6, 6, 6             | 6, 7, 7       |

Chat's median CPU inside `layout()` fell from 704.2 to 160.7 ms during streaming. During pointer input it fell from 53.6 to 9.4 ms, but total main-thread CPU increased: measuring only `layout()` would conceal that tradeoff. Both pointer implementations delivered exactly 114 native Chat hit tests and 186 Agents hit tests in every interval. Median hit-test CPU was 94.9 → 99.8 ms for Chat and 66.3 → 68.0 ms for Agents. There is no demonstrated pointer-only improvement; the observed total increase is about 0.95 percentage points of one core. The default-on flag provides a runtime rollback if that tradeoff is undesirable in normal use.

All legacy intervals recorded zero replacement-clock callbacks, including those following a replacement fixture. Replacement intervals recorded four callbacks per shared tick: 20–24 at idle, 20 while streaming and 24–28 with pointer input. This also checks that closing a fixture does not leave callbacks running in the next one. The one-pass variation reflects tick boundaries in finite intervals; the replacement keeps the one-second cadence.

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

Each `PANEL_LAYOUT_SAMPLE` JSON record contains metrics, bounded invalidation stacks, per-tick CPU and layout counts, and fixture size. Main-thread milliseconds are `main_cpu_percent * seconds * 10`. Missing work counters mean zero. `--without-active-agents`, `--static-stream` and `--pause-following` reproduce the controls. `--sample-output=/tmp/panel.sample.txt` additionally samples the capture process itself; do not combine sampled runs with unsampled timing results.

For visual evidence, `--compare` renders both full panels twice, with the original clock on the left and the replacement on the right; use `size: "3020x930"`. It applies the same input to both fixtures. Its aggregated counters are **not** performance comparison data. Capture each of the three states using the harness's `--attach` option.

## Scope of the evidence

This headless fixture reproduces repeated streaming layout, not the entirety of an installed application's battery use. Synthetic motion exercises native traversal but cannot establish the exact cost of OS hover tracking in a visible window. Idle remains low in this fixture. The instrumentation is also available to existing isolated idle captures when `AppIdleMeasurement` is active; normal use does not collect stacks or CPU timings.

The regression tests keep two clocks synchronized during repeated parent updates, verify cancellation after unmounting, and toggle the engine flag on an existing model. Run them with:

```sh
bazel test //tools/boss/app-macos:BossTestsCoordinatorChatFollow //tools/boss/engine/feature-flags:feature-flags_test --test_output=errors
```
