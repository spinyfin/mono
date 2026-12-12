# Live coordinator turn-end comparison

Date: 2026-12-12 UTC (2026-12-11 local).

The persistent hidden-reply symptom described in [mono#4720](https://github.com/spinyfin/mono/pull/4720) did **not** reproduce in this live comparison. Thirty human turns completed through the real app binding, isolated engine, agent host, bundled ACP adapter, and authenticated Claude: fifteen with the observer fix and fifteen without it. Every settled viewport had the expected 12-point bottom padding. The attached screenshots show this negative result, not a failing-before/passing-after demonstration.

## Method

The new [live capture driver](../../app-macos/Sources/BossCoordinatorChatLiveCapture.swift) hosts the real `ContentView`, including its nested chat hosting view. It shares the normal app model, registers with the engine, waits for the initial coordinator reply, fills the composer draft, and calls the same submit action as the composer. It does not load fixture rows, replace the engine transport, force document sizes, or scroll programmatically. It samples actual transcript geometry and also records frame/bounds notifications between samples. A turn is checked after its real boundary and 500 ms of unchanged observed geometry; measurement precedes screenshot layout work.

The [launcher](../../app-macos/scripts/coordinator-chat-live-capture.py) starts a fresh engine for each run with socket-derived private state, private tmux, isolated app preferences, and the bundled tools. It enables native chat in that engine, uses the normal Claude login, and shuts down the engine and its tmux server afterward. Raw wire/intent journals and app logs remain in the private temporary directory. The screenshots use the quiet `--capture-to` path and in-process `cacheDisplay`; the capture window is never ordered front.

Comparison source:

- Common base: `6fa927755b244f46d55e69fd887bba674f738cbe`.
- With fix: that base plus the capture driver.
- Without fix: the same source with only `CoordinatorChatScrollLayoutCapture.swift` replaced by its contents at `fb09bc9527ed5c1b0b38fd16ad2b703c3a7b5d05^`, before #4720. The source diff was checked against the fix. The fixed file was restored before final validation; the comparison variant is not shipped.
- macOS 27.0.1; Claude Code 2.1.346; bundled adapter 0.110.0-boss.3. Both sides requested `sonnet`; usage events identified `claude-sonnet-5-5`. A fixed model selection keeps that variable consistent across runs. Replies are real model output and are not byte-identical between sessions.

Build and invocation (absolute paths abbreviated as `REPO` and `BUNDLE`):

```sh
bazel build --remote_download_outputs=toplevel \
  //tools/boss/app-macos:Boss //tools/boss/engine/core:engine \
  //tools/boss/agent-host:boss-agent-host //tools/boss/claude-agent-acp:adapter
python3 "$REPO/tools/boss/app-macos/scripts/coordinator-chat-live-capture.py" "$BUNDLE/Boss.app" /tmp/after.png
python3 "$REPO/tools/boss/app-macos/scripts/coordinator-chat-live-capture.py" "$BUNDLE/Boss.app" /tmp/shapes.png --prompts /tmp/shapes.json
```

The comparison app was built with `bazel build --remote_download_outputs=toplevel //tools/boss/app-macos:Boss`. Both builds exited 0. Each of the four launcher invocations and captured app processes exited 0.

## Observations

The default three prompts request twelve numbered garden paragraphs, a real Read of the first ten lines of the isolated `CLAUDE.md` followed by eight season paragraphs, and one approximately 120-word lake paragraph. The second script repeats six shapes twice: a 120-word paragraph, eight numbered paragraphs, a real Read followed by a 100-word paragraph, a twenty-row markdown table, a twenty-line fenced code block that is not executed, and the short reply `A quiet garden.` All prompts forbid file/work-item changes.

| Observer      | Script                    | Human turns | Geometry samples | Settled bottom gap       |
| ------------- | ------------------------- | ----------: | ---------------: | ------------------------ |
| With #4720    | Default                   |           3 |              272 | 12 points for every turn |
| Without #4720 | Default                   |           3 |              197 | 12 points for every turn |
| With #4720    | Six shapes repeated twice |          12 |              878 | 12 points for every turn |
| Without #4720 | Six shapes repeated twice |          12 |              723 | 12 points for every turn |

The two default runs recorded natural document shrink events (35 with the fix, 12 without). These counts are not a performance comparison: the generated text and event batching differ. With the fix, a streamed reply measured 2326.5 points, shrank to 1880.5, then returned to 2326.5 while the viewport was 446 points behind. This corroborates that shrink/regrow can happen with live traffic. It does not show the persistent turn-end failure.

Both builds could be behind at the instant the model reported Idle. For the three default turns, the observed gaps at that boundary were 1876, 752, and 403 points with the fix, and 2407.5, 65.5, and 454 points without it. All six subsequently settled to 12. The final images confirm the finished text and `Turn ended` separator are visible above the Idle status row.

Wire journal correlation confirms these are real prompts and successful replies, not fixture boundaries. The three default human prompt/completion sequence pairs were `57/223`, `224/356`, `357/431` with the fix, and `56/182`, `183/275`, `276/332` without it. Their intent journals each recorded three operator queue/send pairs after the initial engine brief. The extended runs covered human sequences `58–1300` with the fix and `63–955` without it. Every corresponding prompt response had `stopReason: end_turn` and no error. Initial engine-brief replies are excluded from the thirty-turn count.

## Registered screenshots

Six 2120 × 1528 PNGs were read back and attached. Each was produced by the live driver through `--capture-to`, from the full real view hierarchy, after the matching default-script turn settled. No image was synthesized or added to the repository.

| Caption                                                        | Verified                                                            |
| -------------------------------------------------------------- | ------------------------------------------------------------------- |
| Live chat without #4720 observer fix: long reply settled       | Garden ending and turn separator visible; Idle.                     |
| Live chat with #4720 observer fix: long reply settled          | Garden ending and turn separator visible; Idle.                     |
| Live chat without #4720 observer fix: reply after Read settled | Season ending and turn separator visible; Idle.                     |
| Live chat with #4720 observer fix: reply after Read settled    | Season ending and turn separator visible; Idle.                     |
| Live chat without #4720 observer fix: short reply settled      | User prompt, complete lake reply, and turn separator visible; Idle. |
| Live chat with #4720 observer fix: short reply settled         | User prompt, complete lake reply, and turn separator visible; Idle. |

The isolated engine's missing utility API-key banner and critical-priority capability notice are visible on both sides; neither prevented the authenticated coordinator conversation. They were not hidden for the captures. The tool-read reply finished before a qualifying streaming frame was sampled in both default runs, so those turns have settled captures only. Other streaming PNGs and geometry traces remain alongside the private run artifacts.

## Interpretation

The missing live-driver infrastructure identified in the [earlier parity report](coordinator-chat-parity-run.md) is now available, and the live comparison and before/after captures have been performed. The result does not establish that #4720 fixes the originally reported persistent symptom, nor does it disprove the deterministic observer regression test. It establishes that this macOS/adapter/model combination recovered naturally in all thirty observed turns, including the pre-fix observer.

This is programmatic composer submission and quiet offscreen rendering. Physical keyboard input, visible-window scheduling, the original conversation, and the original machine/runtime conditions were not reproduced. The broader eleven-item native-chat parity gate is a separate acceptance exercise; these measurements address turn-end following only. See the [driver usage](../../app-macos/README.md#live-coordinator-turn-end-capture) to repeat the comparison with another prompt sequence.
