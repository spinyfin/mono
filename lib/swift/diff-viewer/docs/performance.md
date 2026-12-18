# Performance

Results against the [design's performance targets](../../../../tools/boss/docs/designs/standalone-native-diff-viewer-component.md#performance-targets), with syntax highlighting connected to the view.

## Summary

**Read the elapsed-time figures with care: they were taken on a machine that was never quiet.** The one-minute load average at the start of a run was between 23.6 and 172, and 16 of the 16 sets of runs include a run that started at a load of 16 or more. Waiting for a quiet machine was capped at about three minutes per set, after which the set ran anyway. Each result is the median of 4 runs, and the runs were stopped after 4 rounds rather than the 7 first planned, because the time available for them ran out. At this load a step that takes 1 ms of work can show 30 ms or more because the thread was not scheduled, so a figure over its target here is not proof of a miss, and a figure under it is evidence of a hit only when the range is also under it. The amounts of work are not affected by load, and are what the tests in CI bound.

- **Work per step is small and fixed.** A scroll step draws at most 8 rows and lays out at most 14 lines on either patch, in either layout. A jump draws at most 55 rows and lays out at most 106 lines. Opening draws 51 rows. These are the same on the 6,387-line patch and the 207,692-line patch; see [work per step](#work-per-step).
- **Added memory without colour is within target.** Median 2.4 MB on the large patch against 30, and 52.4 MB (unified) and 57.9 MB (side by side) on the stress patch against 100. With colour on, the stress patch adds a median 96.9 MB (unified) and 106 MB (side by side). The difference is colour spans the view keeps for every file it has shown, which are held outside the highlighter's 64 MB cache and so are not bounded by it. That is not what the target covers, but it is real growth; see [the highlight cache](#the-highlight-cache).
- **Missed: colouring a 3,000-line Swift file.** The target is 100 ms from the contents arriving. The best of 4 runs was 193 ms, from a run at load 27.2, and the median was 1205 ms. The Rust file hit the target in 1 of 4 runs, with a median of 128 ms. Colouring runs off the main thread, so a miss delays colour and does not stall scrolling.
- **Not confirmed either way under this load:** first drawn frame, longest main-thread block while opening, scroll step and jump times. Medians and ranges are below. The stress patch's longest block was 16.1 ms unified and 22.2 ms side by side against 16 ms, and its median first frame was 991 and 324 ms against 300 ms. These need a rerun on a quiet machine.
- **Not measured here:** the time to diff two 3,000-line files. It is measured by the demo's `time` command, which the change that connected highlighting added.

## Running it

```sh
bazel run -c opt //lib/swift/diff-viewer/Demo:diff_viewer_demo -- bench changes.patch
```

`--mode side-by-side` picks the layout, and `--highlight off` measures the viewer without syntax colour. `--base` and `--base-dir` give the benchmark the files' contents, so the report also gives the time for colour to arrive. The report is JSON.

The two patches are cut from mono's history:

| Patch              | Command                                               | Size                               |
| ------------------ | ----------------------------------------------------- | ---------------------------------- |
| Large pull request | `jj diff -r e9ebb53618cf --git`                       | 6,387 lines, 30 files, 265 KB      |
| Stress             | `jj diff --from 4c5008cd29e6 --to 1b3b742cf66e --git` | 207,692 lines, 1,153 files, 9.7 MB |

The two 3,000-line files for colouring are `tools/boss/engine/core/src/claude.rs` (Rust) and a Swift test file, each with every tenth line changed.

## What is measured

The benchmark opens the patch in a window that is never presented, takes 400 scroll steps of an eighth of the viewport in 8 runs spread down the document, then jumps to every file. The view is hidden, so AppKit draws nothing of its own accord and every draw is one the benchmark asks for and times. The times therefore leave out the window server, compositing and AppKit's layer handling. A check in a real window belongs to the change that adopts the viewer in Boss.

A scroll step's time is the scroll, drawing the strip it exposed, the sticky header, and any redraw needed when changed words or colour arrive from the background. A jump's time is the scroll and drawing the whole viewport; colour that arrives after a jump is a second draw that is not counted in it. "Added memory" is the growth in physical footprint from an empty viewport to the end of the script. The layers figure is read after then showing the view and letting AppKit draw it. The report's peak figure includes the benchmark's own temporary bitmaps, so it is left out here. By default the benchmark colours with the real highlighter; the colour time is from the contents being handed over to the first colour drawn.

## Conditions

Apple M2 Max, 64 GB, macOS 27.0.1 (26A434), optimised build, 1400 by 1000 point viewport at 2x.

The machine was shared and busy. The one-minute load average at the start of each run was between 23.6 and 172. Each set is a "before" run, an "after" run and an uncoloured run of the "after" build, in 4 rounds, with the order of before and after alternating. 16 of the 16 sets are marked ⚠ in [every run](#every-run) because a run in them started at a load of 16 or more; all are included in the medians. One run on the large patch, side by side, took a worst scroll step of 972 seconds, which can only be the process not running; it is included.

## Results, coloured

The default configuration. Each cell is the median over 4 runs, with the range, and the number of runs over the target.

### Large patch

| Measure                                     | Target | Unified: median (range), runs over | Side by side: median (range), runs over |
| ------------------------------------------- | ------ | ---------------------------------- | --------------------------------------- |
| First drawn frame, ms                       | 50     | 16.7 (13.1 to 39.8), 0 of 4        | 17.7 (16.7 to 3878), 1 of 4             |
| Longest main-thread block while opening, ms | 16     | 12.4 (8.2 to 22.0), 1 of 4         | 14.2 (13.1 to 3474), 1 of 4             |
| Scroll step p95, ms                         | 4      | 6.7 (2.3 to 32.6), 3 of 4          | 27.2 (4.9 to 61.7), 4 of 4              |
| Scroll step worst, ms                       | 8      | 54.0 (24.9 to 302), 4 of 4         | 208 (23.0 to 971982), 4 of 4            |
| Jump to a file p95, ms                      | 25     | 9.4 (4.8 to 29.2), 1 of 4          | 34.6 (19.5 to 176), 2 of 4              |
| Jump to a file worst, ms                    | 25     | 11.4 (4.9 to 29.9), 1 of 4         | 144 (32.0 to 316), 4 of 4               |

### Stress patch

| Measure                                     | Target | Unified: median (range), runs over | Side by side: median (range), runs over |
| ------------------------------------------- | ------ | ---------------------------------- | --------------------------------------- |
| First drawn frame, ms                       | 300    | 991 (300 to 1193), 4 of 4          | 324 (121 to 740), 2 of 4                |
| Longest main-thread block while opening, ms | 16     | 16.1 (12.2 to 21.7), 2 of 4        | 22.2 (15.2 to 53.1), 3 of 4             |
| Scroll step p95, ms                         | 4      | 21.7 (4.5 to 97.1), 4 of 4         | 3.9 (2.6 to 4.6), 2 of 4                |
| Scroll step worst, ms                       | 8      | 143 (41.3 to 308), 4 of 4          | 41.4 (15.2 to 95.5), 4 of 4             |
| Jump to a file p95, ms                      | 25     | 46.2 (29.2 to 64.7), 4 of 4        | 20.0 (12.1 to 29.0), 1 of 4             |
| Jump to a file worst, ms                    | 25     | 343 (215 to 701), 4 of 4           | 320 (238 to 460), 4 of 4                |

## Work per step

The most work any run did in one step, with colour on. It was the same with colour off. This is what the tests in CI bound, rather than elapsed time.

| Patch, layout        | Rows drawn per scroll step | Lines laid out per scroll step | Rows drawn per jump | Lines laid out per jump |
| -------------------- | -------------------------- | ------------------------------ | ------------------- | ----------------------- |
| Large, unified       | 8                          | 7                              | 55                  | 53                      |
| Large, side-by-side  | 8                          | 13                             | 55                  | 74                      |
| Stress, unified      | 8                          | 7                              | 55                  | 53                      |
| Stress, side-by-side | 8                          | 14                             | 55                  | 106                     |

## Memory

Added memory is below. The uncoloured figure is what the design's target covers.

| Patch, layout        | Added memory, coloured, MB | Added memory, uncoloured, MB | With AppKit's layers, coloured / uncoloured, MB |
| -------------------- | -------------------------- | ---------------------------- | ----------------------------------------------- |
| Large, unified       | 11.4 (9.4 to 14.5)         | 2.4 (2.1 to 2.6)             | 60.2 / 51.1                                     |
| Large, side-by-side  | 7.5 (4.4 to 14.8)          | 2.7 (2.6 to 2.8)             | 53.9 / 51.4                                     |
| Stress, unified      | 96.9 (94.2 to 125)         | 52.4 (46.8 to 63.8)          | 146 / 101                                       |
| Stress, side-by-side | 106 (85.9 to 128)          | 57.9 (49.8 to 66.2)          | 157 / 107                                       |

### Large patch

| Measure                      | Target | Unified: median (range), runs over | Side by side: median (range), runs over |
| ---------------------------- | ------ | ---------------------------------- | --------------------------------------- |
| Added memory, uncoloured, MB | 30     | 2.4 (2.1 to 2.6), 0 of 4           | 2.7 (2.6 to 2.8), 0 of 4                |

### Stress patch

| Measure                      | Target | Unified: median (range), runs over | Side by side: median (range), runs over |
| ---------------------------- | ------ | ---------------------------------- | --------------------------------------- |
| Added memory, uncoloured, MB | 100    | 52.4 (46.8 to 63.8), 0 of 4        | 57.9 (49.8 to 66.2), 0 of 4             |

## Colour time

Time from the file's contents being handed to the view to colour being drawn, for a 3,000-line file, with grammar loading included. Target 100 ms.

| File               | Target | Median (range)     | Runs at or under target | Load at start          |
| ------------------ | ------ | ------------------ | ----------------------- | ---------------------- |
| Rust, 2,985 lines  | 100    | 128 (97.0 to 584)  | 1 of 4                  | 28.2, 17.9, 36.6, 52.3 |
| Swift, 2,996 lines | 100    | 1205 (193 to 2142) | 0 of 4                  | 27.2, 46.6, 42.8, 46.9 |

## The highlight cache

The highlighter's cache is bounded at 64 MB by construction and the benchmark does not exercise that bound. The view also keeps the colour spans of every file it has wanted colour for, so that scrolling back does not recolour; these are outside that cache and grow with the number of files visited. On the stress patch, which visits all 1,153 files, they are most of the difference between the coloured and uncoloured memory above. Bounding them is not done here.

## Changes made for the targets

Three changes came out of measuring. "Before" is this benchmark built without them, on top of the same highlighting.

1. Changed words and colour arriving from the background redraw only the rows that were drawn without them, not the whole viewport.
2. The rows of each file are projected in parallel.
3. Common glyphs are rasterised off the main thread when the view is made, before there is a document.

Each cell is the median before and after in milliseconds, with the number of rounds in which "after" was lower, out of 4.

| Patch, layout        | First frame       | Longest block     | Scroll p95        | Scroll worst      |
| -------------------- | ----------------- | ----------------- | ----------------- | ----------------- |
| Large, unified       | 17.0 → 16.7 (2/4) | 13.2 → 12.4 (2/4) | 2.9 → 6.7 (0/4)   | 12.4 → 54.0 (0/4) |
| Large, side-by-side  | 27.1 → 17.7 (3/4) | 21.0 → 14.2 (3/4) | 16.6 → 27.2 (2/4) | 123 → 208 (1/4)   |
| Stress, unified      | 1044 → 991 (2/4)  | 36.3 → 16.1 (4/4) | 29.9 → 21.7 (3/4) | 123 → 143 (1/4)   |
| Stress, side-by-side | 220 → 324 (1/4)   | 32.8 → 22.2 (3/4) | 11.9 → 3.9 (4/4)  | 130 → 41.4 (3/4)  |

The clear gains are on the stress patch: the longest block while opening is lower in 4 of 4 rounds unified and 3 of 4 side by side, and scroll steps are faster side by side in 4 of 4. On the large patch the changes show no gain here, and unified scroll steps were slower in every round, which at this load is more likely the machine than the code, but is not shown to be. Every other cell is mixed and should be read as no measurable change.

## Every run

Each cell is before → after → after with `--highlight off`. Times are in milliseconds. ⚠ marks a set with a run that started at a one-minute load of 16 or more.

| Patch, layout, pair       | Load (before → after → uncoloured) | First frame        | Longest block      | Scroll p95 / worst                      | Jump p95 / worst                        | Added MB           |
| ------------------------- | ---------------------------------- | ------------------ | ------------------ | --------------------------------------- | --------------------------------------- | ------------------ |
| Large, unified, 1 ⚠       | 42.5 → 43.5 → 45.6                 | 35.3 → 13.1 → 57.7 | 25.8 → 8.2 → 41.2  | 6.0 / 65.7 → 8.0 / 71.3 → 38.2 / 221    | 17.3 / 27.2 → 10.1 / 11.2 → 17.3 / 21.8 | 13.6 → 9.4 → 2.1   |
| Large, unified, 2 ⚠       | 40.9 → 35.7 → 45.0                 | 14.5 → 39.8 → 15.2 | 10.7 → 22.0 → 11.0 | 2.7 / 11.1 → 32.6 / 302 → 1.4 / 6.5     | 9.0 / 22.1 → 8.8 / 11.6 → 4.3 / 4.4     | 13.3 → 11.0 → 2.5  |
| Large, unified, 3 ⚠       | 113 → 120 → 104                    | 13.8 → 17.6 → 24.0 | 11.0 → 13.5 → 16.6 | 1.2 / 6.0 → 2.3 / 36.7 → 31.9 / 639     | 3.8 / 3.8 → 4.8 / 4.9 → 3.2 / 3.3       | 14.0 → 14.5 → 2.3  |
| Large, unified, 4 ⚠       | 34.6 → 28.3 → 32.9                 | 19.5 → 15.8 → 16.6 | 15.4 → 11.2 → 8.5  | 3.1 / 13.6 → 5.4 / 24.9 → 5.3 / 56.9    | 5.6 / 6.3 → 29.2 / 29.9 → 45.8 / 62.0   | 14.3 → 11.7 → 2.6  |
| Large, side-by-side, 1 ⚠  | 40.8 → 37.2 → 38.9                 | 20.9 → 18.3 → 17.5 | 16.9 → 13.1 → 12.2 | 3.4 / 61.4 → 5.2 / 96.6 → 2.4 / 7.2     | 20.6 / 68.5 → 176 / 212 → 5.3 / 5.7     | 14.0 → 7.7 → 2.8   |
| Large, side-by-side, 2 ⚠  | 51.2 → 53.0 → 50.0                 | 26.6 → 16.7 → 15.2 | 20.2 → 13.3 → 11.1 | 61.1 / 299 → 49.1 / 319 → 1.8 / 6.1     | 46.3 / 141 → 19.5 / 75.5 → 4.7 / 11.7   | 6.5 → 7.3 → 2.7    |
| Large, side-by-side, 3 ⚠  | 151 → 172 → 165                    | 2076 → 3878 → 18.0 | 52.7 → 3474 → 12.3 | 5.4 / 91.2 → 61.7 / 971982 → 68.8 / 188 | 21.9 / 75.2 → 44.8 / 316 → 461 / 655    | 13.6 → 4.4 → 2.6   |
| Large, side-by-side, 4 ⚠  | 36.7 → 36.8 → 35.0                 | 27.6 → 17.0 → 22.5 | 21.9 → 15.2 → 16.8 | 27.8 / 155 → 4.9 / 23.0 → 10.4 / 93.9   | 11.9 / 18.7 → 24.4 / 32.0 → 47.2 / 83.5 | 15.2 → 14.8 → 2.7  |
| Stress, unified, 1 ⚠      | 87.9 → 68.2 → 64.7                 | 528 → 1058 → 1449  | 80.2 → 15.6 → 14.6 | 19.2 / 81.3 → 16.7 / 143 → 63.7 / 335   | 30.5 / 327 → 64.7 / 701 → 9.1 / 281     | 90.1 → 94.2 → 46.8 |
| Stress, unified, 2 ⚠      | 66.4 → 58.9 → 71.5                 | 1357 → 300 → 935   | 29.0 → 16.6 → 18.1 | 9.6 / 27.6 → 4.5 / 41.3 → 9.9 / 125     | 16.5 / 173 → 39.4 / 334 → 14.3 / 287    | 96.6 → 97.9 → 47.9 |
| Stress, unified, 3 ⚠      | 158 → 152 → 102                    | 2786 → 924 → 1417  | 31.7 → 12.2 → 15.8 | 75.9 / 281 → 26.8 / 142 → 38.5 / 227    | 43.4 / 313 → 29.2 / 215 → 55.9 / 338    | 91.5 → 125 → 56.9  |
| Stress, unified, 4 ⚠      | 59.4 → 40.0 → 51.7                 | 730 → 1193 → 196   | 40.9 → 21.7 → 26.6 | 40.5 / 165 → 97.1 / 308 → 21.0 / 201    | 63.9 / 370 → 53.0 / 351 → 9.5 / 101     | 104 → 95.8 → 63.8  |
| Stress, side-by-side, 1 ⚠ | 46.7 → 39.5 → 35.2                 | 157 → 123 → 227    | 50.5 → 22.1 → 21.2 | 12.7 / 140 → 2.6 / 34.1 → 16.5 / 81.2   | 14.9 / 212 → 29.0 / 460 → 12.3 / 257    | 86.9 → 98.8 → 49.8 |
| Stress, side-by-side, 2 ⚠ | 30.1 → 33.2 → 23.6                 | 283 → 740 → 108    | 25.2 → 53.1 → 15.3 | 7.8 / 28.9 → 4.6 / 95.5 → 1.5 / 2.5     | 10.2 / 51.2 → 12.1 / 265 → 6.7 / 58.2   | 91.9 → 85.9 → 50.0 |
| Stress, side-by-side, 3 ⚠ | 42.7 → 36.8 → 38.7                 | 118 → 121 → 335    | 24.7 → 15.2 → 15.7 | 11.0 / 120 → 3.3 / 48.7 → 2.5 / 6.5     | 13.8 / 109 → 22.7 / 375 → 17.7 / 190    | 126 → 128 → 65.7   |
| Stress, side-by-side, 4 ⚠ | 39.2 → 39.0 → 39.6                 | 342 → 526 → 137    | 40.3 → 22.3 → 18.5 | 14.4 / 148 → 4.6 / 15.2 → 3.7 / 14.4    | 13.0 / 315 → 17.3 / 238 → 12.7 / 120    | 129 → 113 → 66.2   |

Colour time runs:

| File, run  | Load | Colour arrived after contents, ms |
| ---------- | ---- | --------------------------------- |
| Rust, 1 ⚠  | 28.2 | 106                               |
| Rust, 2 ⚠  | 17.9 | 97.0                              |
| Rust, 3 ⚠  | 36.6 | 150                               |
| Rust, 4 ⚠  | 52.3 | 584                               |
| Swift, 1 ⚠ | 27.2 | 193                               |
| Swift, 2 ⚠ | 46.6 | 2142                              |
| Swift, 3 ⚠ | 42.8 | 1962                              |
| Swift, 4 ⚠ | 46.9 | 449                               |
