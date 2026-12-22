# PR diff exit during initial Markdown layout

## Incident and scope

On December 22, 2026, the app disappeared while displaying
[mono#5377](https://github.com/spinyfin/mono/pull/5377). Reopening that PR
repeated the exit on the same app version while the engine survived.
That repeat was on 1.0.1562: at 15:38:55 CET app PID 61073 replaced 14807
and attached to the same engine PID 15154 after a matching-version check.

The earlier update trail does not establish how the original app exited:
version 1.0.1560, PID 94197, staged 1.0.1562 at 15:28:55.050 CET and was
still active at 15:34:43. A different startup process, PID 14302, requested
the swap at 15:35:15.959 and logged its own startup exit. The helper waited
for that PID. PID 14807 subsequently requested the old engine's shutdown.
Those records explain the later engine restart, not PID 94197's exit.
No fresh Boss crash report was supplied for the incident.

The exact displayed revision and interaction remain unknown. The replay uses
the two-file snapshot whose head was already committed before the incident:

- Head: `19a7e4cd41d12e67719271f26b4618e10d33eb2d`.
- Base: `4e055203f301e0a866abba25490bbb3a8a3672f2`.
- `tools/boss/docs/investigations/nativelink-linux-spot-test-only-routing.md`:
  394 additions.
- `tools/boss/engine/core/tests/coordinator_acceptance_scenarios.rs`:
  one addition.
- Longest patch line: 2,197 characters.

`app-macos/Tests/Fixtures/pr5377.json` preserves both GitHub patches and
their metadata together. The test checks those input dimensions before
rendering. It uses no installed app, live engine, or production state.

A second report identified [mono#5399](https://github.com/spinyfin/mono/pull/5399),
head `410271f54df29abdfc08c50e050a6dacc4442313`, base
`e01370ffb58928e035bc988a78611ced6bd554a1`. Its snapshot is preserved as
`app-macos/Tests/Fixtures/pr5399.json`: one `BOSS_COORDINATOR.md` file,
two additions, no deletions, longest patch line 1,650 characters. The
unchanged hunk context contains an em dash. Contrary to the initial report
that the additions were ASCII, the fetched added text also contains a
curly apostrophe (`U+2019`). The actual fixture retains that character.

## Demonstrated failure

The complete snapshot traps during `DiffView.updateNSView` →
`DiffNSView.reload` → `DiffLayout.init` → `wrappedLineCount`.
The same failure reduces to one Unicode Markdown line before the viewport
has a size. It does not need an update, a second app instance, or a quit.
It also does not require the original long lines or resource pressure.

`DiffNSView.reload` uses `CGFloat.greatestFiniteMagnitude` when the viewport
is not yet wider than one point. `DiffLayout` also uses that initial default.
The wrap cache formerly computed its width key as
`Int((width * 10).rounded())`. A width of
`1.7976931348623157e+308` overflows the multiplication to infinity, and the
conversion to `Int` traps. Smaller finite widths outside the integer range
can also trap. The fast path for fitting ASCII lines returns before building
the key, which is why ordinary short ASCII fixtures did not expose this.

The fix keeps the finite column width as a floating-point cache key. It does
not clamp the viewport, truncate text, skip wrapping, or catch the trap.
Once the real viewport arrives, normal row-height rebuilding still applies.
The renderer remains covered by the existing default-on `native_diff_viewer`
runtime switch; no engine or update behavior changes.

This stack is distinct from the separately investigated intermittent
`NSInvalidArgumentException` in `DiffMetrics.init(fontSize:)`. No font
measurement or warm-up code is changed here.

## Other exit paths checked

- Closing the tagged main window requests application termination. Auxiliary
  windows do not take that path. Closing the last window can terminate when
  there are no active workers. These decisions are unchanged.
- The normal quit callback accepts termination, then applies the existing
  swap-on-quit behavior. The startup swap exits directly only after arming
  the relaunch helper. Neither is required by the reproducer.
- The relaunch helper waits for the old PID; it does not kill that process
  to begin the swap. Its rollback logic can terminate a failed new launch.
- Current app Swift and shell sources contain no duplicate-launch
  termination routine. `NSSupportsAutomaticTermination` is false.

The isolated replay establishes a concrete crash mechanism for the supplied
diff. Without the original process's termination record, it cannot prove
that every reported disappearance followed that mechanism.

## Controlled comparison

The same `PRDiffContent` hosting-window helper opens each input and renders
its native view. On the old width-key implementation:

| Input                                                               | Old width key       | Fixed width key |
| ------------------------------------------------------------------- | ------------------- | --------------- |
| Existing `files` component fixture                                  | Passed              | Passed          |
| Actual Rust file from #5377 alone                                   | Passed              | Passed          |
| Actual #5377 Markdown with only non-ASCII scalars replaced          | Passed              | Passed          |
| Complete #5377 diff with wrapping off                               | Passed              | Passed          |
| Complete #5377 diff with wrapping on                                | Width-key trap      | Passed          |
| Actual #5399 diff with wrapping on                                  | Same width-key trap | Passed          |
| #5399 with additions made ASCII, unchanged Unicode context retained | Same width-key trap | Passed          |

The first four controls passed in one process before #5399 trapped. These
controls isolate the reported failure to initial wrapping of the Unicode
Markdown; neither the Rust file nor the long ASCII lines in this fixture
reproduces it. Wrapping is disabled only in that test control, never by the
fix.

The context-only variant also trapped after all four controls passed, with
no failed assertion before the trap. Unicode need not occur in an added
line: unchanged context takes the same wrap-count path.

## Reproduction

Run the isolated tests through Bazel:

```sh
env -u BOSS_EVENTS_SOCKET bazel test //tools/boss/app-macos:PRDiffReopenTests
env -u BOSS_EVENTS_SOCKET bazel test //lib/swift/diff-viewer/Tests/DiffViewer:DiffViewerTests
```

Before the fix, the complete snapshot terminated the standalone XCTest
process with `Trace/BPT trap: 5` during initial document preparation.
A temporary test-only stack recorder localized the trap to
`wrappedLineCount`; it was removed after diagnosis. The minimal Unicode
regression also trapped, with the maximum finite width logged immediately
before conversion. Both Bazel test invocations returned exit code 3.

The complete-snapshot regression reopens the viewer four times, switches
both layouts and wrapping states, selects each file, resizes the window,
and renders into a bitmap. The smaller regression checks that initial
Unicode rows stay one line tall and gain wrapped height after narrowing.

After the fix, the combined Bazel test command returned exit code 0:
119 diff-viewer tests and seven app replay/control tests passed. Each of
the two actual PR snapshots completed four openings with the interactions
above. The context-only variant also passed. No further live reproduction
was needed to validate this correction.
