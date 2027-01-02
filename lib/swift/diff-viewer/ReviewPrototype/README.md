# Review Lab

```sh
bazel run -c opt //lib/swift/diff-viewer/ReviewPrototype:review_prototype
```

The target includes its local fixtures in runfiles; it does not depend on the launch directory. For a built launcher, keep `review_prototype` and `review_prototype.runfiles` together and invoke the launcher by its absolute path. Copying only `review_prototype_bin` does not package the fixtures. To launch outside the checkout after building:

```sh
bazel build -c opt --remote_download_outputs=toplevel //lib/swift/diff-viewer/ReviewPrototype:review_prototype
/absolute/path/to/checkout/bazel-bin/lib/swift/diff-viewer/ReviewPrototype/review_prototype
```

A standalone, local macOS 15+ prototype. It opens in Open on demand; switch between Single column, Margin cards, Follow along, and Open on demand, then choose a small, medium, or large merged PR. The light/dark switch applies to both prose and the native diff viewer.

Dotted names in any diff have hand-authored explanations. Hover for 350 milliseconds to see the value or default, its meaning in this change, and a pinned source location. Click the name to pin the card and select its text. With focus in the code, **A** and **Shift-A** move between names and **Return** pins one; VoiceOver exposes an Open action on each marked row. **Escape**, clicking elsewhere, scrolling, changing the document or changing layout closes it. Cards sit above or below the name inside the window. Use the diff layout picker for unified or side-by-side code.

Click a passage number or title, or choose **Explore this change** (or **Follow this passage**). The heading is one keyboard-accessible action; body prose remains selectable. Key lines combines the passage's explanation with the selected code. Continue through File diff and Context; **Shallower** and **Back to guide** return without replacing the reader. Margin cards expand beside their passage in a bounded card that overlays later cards without moving the prose. The card keeps Close card and the comment composer on screen by shrinking the diff and thread list; extra trailing space in the guide lets the last passage's card scroll fully into view. A passage's View conversation reopens both guide and code-line threads, and the line picker marks commented lines. The inventory coverage toggle changes only the filter. In narrow windows, detail opens over the guide. Follow along uses explicit passage selection so an incidental scroll does not change the code being inspected. Open on demand keeps the guide at its full measure by using an overlay until both columns fit.

Use **Ask**, **Comment** under the prose, **Comment on this explanation**, or **Comment on line**. The line picker includes original old/new line numbers and a code search. Code comments retain their file, side, and line independently of the selected passage. Choose a question or a change request, use **Try example** or type text, then submit. Replies are labeled canned examples; revisions are simulated on the same sample PR. Nothing is sent, saved between launches, or connected to Boss.

**All files** exposes the complete original patch, including files beyond the authored guide. Filter by filename or guide coverage, and mark files reviewed for this session. Coverage describes file links, not a claim that every hunk in a linked file is explained.

## Fixtures

- Small: [#5800](https://github.com/spinyfin/mono/pull/5800), makes the agent clock flag take effect in open windows, three files.
- Medium: [#2886](https://github.com/spinyfin/mono/pull/2886), stops the Mac app replacing an engine that is only slow to answer, four files.
- Large: [#2860](https://github.com/spinyfin/mono/pull/2860), gives a restarted coordinator a handoff note from the previous session, 24 files.

Each `.patch` is the unchanged output of `gh pr diff NUMBER -R spinyfin/mono`. Provenance JSON records merge time, merge/base/head commits, and GitHub's file inventory. Narrative JSON is hand-authored; its `guideSource` names the existing guide it adapts where available. A passage's `keyRanges` explicitly selects one or more new-file ranges, possibly across files. The loader preserves changed-line kinds and old/new line numbers, fills missing patch context from exact source windows in `*-sources.json`, and labels gaps with the number of hidden lines. Those snapshots record their source commit. Each explanation's off-excerpt references identify the source window supporting the statement. The complete original file patch remains available at the next depth. Gap expansion belongs to the shared viewer; this prototype only labels gaps.

`*-originals.json` stores the full original text of every changed file (an empty base for an addition), pinned to each PR’s recorded base commit and checked against every old Git blob identity in its patch. The loader applies each full patch to that base and rejects mismatches. Every diff surface also receives this local contents provider. Key excerpts retain the verified complete sides through `DiffDocument.excerpt(patch:)`: each displayed line is checked against the full source instead of applying a cut-down patch with earlier edits missing. This preserves real line numbers and syntax context, including the middle of Rust expressions and strings. Excerpt gaps stay labeled and do not expand because they may hide other edits; use File diff for complete changes and expandable unchanged context. Annotation definitions include exact source lines at the recorded sample commit; their uses are scoped to specific ranges rather than guessed globally from a name.

For real PRs, a model could emit these annotations alongside its explanation, adding output tokens and source-verification work to that existing request. Code lookup could instead resolve names through a parser or language server and read initializers, with indexing, language support, and repository-fetch costs; interpreting a value's role in the change would still need authored or model-written prose. This prototype implements neither producer.

## Verification and captures

```sh
bazel test //lib/swift/diff-viewer/ReviewPrototype:prototype_test //lib/swift/diff-viewer/ReviewPrototype:annotation_test //lib/swift/diff-viewer/ReviewPrototype:live_view_test //lib/swift/diff-viewer/ReviewPrototype:live_diff_test
bazel run -c opt //lib/swift/diff-viewer/ReviewPrototype:review_prototype -- --capture /tmp/review-lab-captures
```

The annotation target separately verifies complete-file and excerpt projections, original Git blobs, source-backed name definitions, delayed hover, pointer and keyboard pinning, accessible card text, dismissal, and placement. Keeping these interactions in their own test preserves the existing per-test deadlines as coverage grows.

The test checks fixture grounding, short key excerpts, feedback routing and isolation, inventory filter preservation, a route back to code-line conversations, narrow-overlay close behaviour, both scroll offset and visible passage position through every depth at 760, 1100, 1280, 1440, and 1950 points, the introduction after a sample switch, and that an expanded Margin card with a Key lines reply keeps its header and composer inside the card — including after scrolling the last passage — and at the 740-point window height. Capture uses real SwiftUI and DiffViewer views in never-presented windows with prohibited activation. It writes 112 individual screens (96 navigation states and 16 feedback states) and 28 captioned contact sheets, preserving each panel's original size. `attachments.tsv` lists sheet paths and captions for `boss attach`. There are no network or model calls. Capture is an explicit export; ordinary interaction keeps state only in memory.

The additional live tests keep one mounted SwiftUI hierarchy while changing design, appearance, passage, depth, file, and sample, and require complete-file highlighting for every supported file and excerpt; hunk-only colour cannot satisfy the audit. They also exercise the actual window factory at large and small screen sizes. The scroll test sends three sequences of 60 precise 12-point wheel events at a requested 120 Hz through the main queue and the hit-tested responder, logging delivery latency, full-viewport paint time, and distance. These tests run from a temporary directory with the checkout fallback disabled. They never present a window. Phased WindowServer gesture routing and physical trackpad input are not simulated by unordered windows.

For comparable scrolling measurements on one machine, use `bazel test --strategy=TestRunner=local --local_test_jobs=1 --runs_per_test=3 //lib/swift/diff-viewer/ReviewPrototype:live_diff_test --test_output=all`, then the same command with `-c opt`. Builds still use the configured remote executor and caches. The live AppKit loop must run outside a Swift concurrency job: putting `NSApplication.run()` inside `async main` blocks queued main-thread work, including highlighting. A shared highlighter also retains its cache across view updates. Optimisation does not fix a blocked main queue; the documented opt command is intended for interactive use.

The prototype has private Bazel targets and no dependency on Boss app, engine, or protocol code. Its verification uses package-scoped viewer diagnostics alongside the public annotation and excerpt APIs. The reader derives its body from the macOS system body font with a 1.12 scale, leading of 0.47 times that size, and level-two headings of 1.30 times that size. Its 640-point content limit matches `MarkdownDocumentMeasure.proseContent` (720 points minus two 40-point insets). This matches those specific metrics, not the production renderer's complete layout or paragraph/heading treatment.

`--capture-revision /absolute/output/directory` batches every depth and inventory design in both appearances, and writes real-reader images plus JSON fixtures for the Boss `guide-typography` component scene. That scene places the same guide text in the production renderer beside the unscaled prototype capture for comparison.

With a detail pane open, the guide receives its 640-point measure, two 28-point outer margins, and the system's scrollbar width when scrollbars consume space. The remaining width goes to code. Both pane designs require at least 440 points for detail (1137-point split threshold with overlay scrollbars); Margin cards reserve a trailing 28-point inset as well (1165-point threshold with overlay scrollbars). The thresholds grow by the reserved scrollbar width for legacy scrollbars. The guide stays centered with Open on demand closed. Passage spacing is constant while opening and closing, so separators cannot shift the reading position.

`--capture-feedback /absolute/output/directory` captures the combined level at 1280, 1440, and 1950 points in Follow along and Open on demand, medium-passage depths in the other designs, small/large examples, test assertions, defaults, and explanation/code conversations, all in light and dark. Its twelve original-scale contact sheets and `attachments.tsv` are suitable for `boss attach`. Inline prose uses Textual, as Boss does, with the editorial code font ratio and light/dark fills.

`--capture-names /absolute/output/directory` batches Open on demand key excerpts for all three samples and a pinned recovery-threshold card in light/dark and unified/side-by-side modes. Four contact sheets and `attachments.tsv` record the real UI at original point scale.

`--capture-openings /absolute/output/directory` writes the opening view of each sample in Open on demand, in light and dark, with `attachments.tsv` captions.
