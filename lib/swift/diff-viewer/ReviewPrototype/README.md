# Review Lab

```sh
bazel run //lib/swift/diff-viewer/ReviewPrototype:review_prototype
```

A standalone, local macOS prototype. Switch between Single column, Margin cards, Follow along, and Open on demand, then choose a small, medium, or large merged PR. The light/dark switch applies to both prose and the native diff viewer.

Read a passage and choose **Explore this change** (or **Follow this passage**). Step through Why, Key lines, File diff, and Context; **Shallower** and **Back to guide** return without replacing the reader. Margin cards expand beside their passage in a bounded scrolling card that overlays later cards without moving the prose. In narrow windows, detail opens over the guide. Follow along uses explicit passage selection so an incidental scroll does not change the code being inspected. Open on demand keeps the guide at its full measure by using an overlay until both columns fit.

Use **Ask**, **Comment** under the prose, **Comment on this explanation**, or **Comment on line**. The line picker includes original old/new line numbers and a code search. Code comments retain their file, side, and line independently of the selected passage. Choose a question or a change request, use **Try example** or type text, then submit. Replies are labeled canned examples; revisions are simulated on the same sample PR. Nothing is sent, saved between launches, or connected to Boss.

**All files** exposes the complete original patch, including files beyond the authored guide. Filter by filename or guide coverage, and mark files reviewed for this session. Coverage describes file links, not a claim that every hunk in a linked file is explained.

## Fixtures

- Small: [#5800](https://github.com/spinyfin/mono/pull/5800), a clock-switch notification fix, three files.
- Medium: [#2886](https://github.com/spinyfin/mono/pull/2886), engine identity and recovery decisions, four files.
- Large: [#2860](https://github.com/spinyfin/mono/pull/2860), coordinator handoff across restarts, 24 files.

Each `.patch` is the unchanged output of `gh pr diff NUMBER -R spinyfin/mono`. Provenance JSON records merge time, merge/base/head commits, and GitHub's file inventory. Narrative JSON is hand-authored; its `guideSource` names the existing guide it adapts where available. A passage's `key` selects a real hunk by content, and `keyRange` names the new-file line range to excerpt from it with a recomputed hunk header and original line numbers. The complete file patch remains available at the next depth. Context explanations describe surrounding responsibilities; they do not pretend patch context is a complete source file.

## Verification and captures

```sh
bazel test //lib/swift/diff-viewer/ReviewPrototype:prototype_test
bazel run //lib/swift/diff-viewer/ReviewPrototype:review_prototype -- --capture /tmp/review-lab-captures
```

The test checks fixture grounding, short key excerpts, feedback routing and isolation, narrow-overlay close behaviour, and both scroll offset and visible passage position through every depth at 760, 1100, and 1440 points, plus the introduction after a sample switch. Capture uses real SwiftUI and DiffViewer views in never-presented windows with prohibited activation. It writes 96 individual screens and 28 captioned contact sheets, preserving each panel's original size. `attachments.tsv` lists sheet paths and captions for `boss attach`. There are no network or model calls. Capture is an explicit export; ordinary interaction keeps state only in memory.

The prototype has private Bazel targets and no dependency on Boss app, engine, or protocol code. It uses the existing diff viewer through its public API. The reader reproduces Boss's editorial system-sans measurements locally, keeping the baseline independent of the production app.
