# Standalone native diff viewer component

Boss users currently have to switch to GitHub's UI or use the app's basic built-in diff viewer to inspect changes. This design proposes a richer native diff experience inside Boss, built as a standalone, reusable component. When fully implemented, it will give users a seamless, visually attractive way to review changes without leaving the app, with syntax highlighting, side-by-side views and smooth scrolling through large diffs.

## Scope vs. the ask

- **What was asked:** "A fast, syntax-highlighted native macOS diff viewer lives in mono as a standalone library with no Boss dependency, and Boss uses it for its diff views"
- **What this design solves:** Defines the reusable library, its rendering and highlighting approach, and how both Boss diff surfaces adopt it so users can review changes within the app.
- **Scope changes:** Decision S1: the library accepts two files, or a base file and a patch, as well as a patch alone. The repo owner asked for this in review, because having the files improves the experience: the diff can be computed when no patch exists, and colour can be exact. It adds one plan entry.
- **Not delivered:** This document specifies the design and implementation plan; it does not implement the viewer or change the app. Editing, staging, review comments and find-in-diff are left out of this version, as detailed below. Line wrapping for Markdown and expanding unchanged context have been added to the library since the first version.

Success means the standalone library builds and runs without Boss, meets the performance and highlighting accuracy targets below, and powers both Boss diff surfaces. Today Boss has neither that library nor syntax highlighting or side-by-side diffs; the completed implementation must demonstrate all three.

## Design context

- Date: 2026-12-16
- Status: proposed; nothing is implemented yet
- Location: new library at `lib/swift/diff-viewer/`; Boss is its first consumer
- Platform: macOS 14 or later, AppKit with a SwiftUI wrapper, built by Bazel
- Source snapshot: mono `1b3b742cf66e`
- Related: [Navigator Work](navigator-work-view.md), [mono#4919](https://github.com/spinyfin/mono/pull/4919) (pull request diff request), [mono#4948](https://github.com/spinyfin/mono/pull/4948) (current viewer)

To make that experience reliable, diffs must open and scroll without stalls, and highlighting must never mislead when the viewer sees only fragments of a file. The library draws its own rows, highlights whole files with tree-sitter when it has them, and colours cautiously when it does not.

## Verdict

Build `lib/swift/diff-viewer/` as three Swift modules (model, highlighting, view) with no Boss dependency. Draw rows in one custom AppKit view over an exact height index. Accept a patch, a base file and a patch, or two files, and turn all three into the same model. Highlight from full file contents when the input or an optional provider supplies them, after checking them against the patch; otherwise use a hunk-only path that drops any colour a single line cannot justify. Boss adopts it behind a runtime switch that is on by default, with the current viewer kept as the off position.

## Goals

- Show multi-file unified diffs natively, in unified and side-by-side form, from one shared model, with changed words marked inside changed lines.
- Meet the [performance targets](#performance-targets) on two named real patches of 6,387 and 207,692 lines.
- Highlight Rust, Swift, TypeScript, Python, YAML, Markdown and Starlark with tree-sitter, off the main thread, with a bounded cache.
- Accept whichever input the host has: a patch alone, a base file and a patch, or two files. With two files the library computes the diff. More input improves the result, and a patch alone is always enough.
- Stay independent: no Boss code, protocol or engine, and no knowledge of GitHub.
- Be built, tested, demonstrated and captured without Boss.
- Replace Boss's current diff rendering on both surfaces, with a runtime way back.

## Non-goals

- Comments, annotations or review threads. [Future extensibility](#future-extensibility) shows where they would attach.
- Editing, staging, applying or resolving diffs.
- Find-in-diff. Line wrapping for Markdown and expanding unchanged context are in the library; see [Hidden context](#hidden-context).
- Comparing directories or detecting renames. The host says which two files belong together.
- Removing the old Boss viewer. That follows a judgement that the new one is proven, which this plan cannot schedule.

## What exists today

### Shared Swift code in mono

There is none: every `.swift` file is under `tools/boss/`. Shared Rust libraries live in `lib/rust/<name>`, so `lib/swift/<name>` extends the existing convention rather than adding a new top-level directory.

Two existing arrangements do not work for a library outside Boss:

- **Third-party Swift packages** come from `tools/boss/app-macos/Package.swift`, the only manifest `MODULE.bazel` reads. A standalone library cannot declare its dependencies in Boss's manifest.
- **CI** builds Swift only under `//tools/boss/app-macos/...` and `//tools/boss/installer/...`, on a macOS agent. The Linux step builds everything else. Without CI changes, a Swift package in `lib/` would reach Linux, which has no Swift toolchain, and its tests would not run in the macOS pull request step.

### Diff surfaces in Boss

Both surfaces use the same view, `PRDiffView` in `tools/boss/app-macos/Sources/PRDiffView.swift`.

| Surface            | Where it is created           | How it is reached                                              |
| ------------------ | ----------------------------- | -------------------------------------------------------------- |
| Navigator Diff tab | `WorkNavigatorActivity.swift` | Selecting a work item that has a pull request                  |
| `pr-diff` window   | `BossMacApp.swift`            | `PRDiffLink` in board card footers and the review guide header |

The navigator review pane and the merge repair view link to GitHub and draw no diff themselves. A search of the app for hunk markers, diff headers and fenced `diff` blocks found no other diff renderer.

`PRDiffView` shows a header, a file list, and one selected file. Each patch line is a SwiftUI `Text` in a `LazyVStack`, coloured green or red as a whole. It has text selection, but no syntax highlighting, line numbers, side-by-side view or changed-word marking.

### Data Boss already has

The engine's `get_pr_diff` request returns a snapshot: base and head commits, and per file a path, status, line counts, previous path and patch text. Three facts shape the design:

- Patches arrive **per file**, starting at `@@`, with no `diff --git` or `---`/`+++` headers.
- A patch may be missing, with a reason: too large (for GitHub, or over Boss's limit of 256 KiB per file), incomplete, or no text patch. Today those files show only a message. For the first two, the file contents would be enough to compute the diff.
- GitHub computes pull request patches against the **merge base**, while the snapshot's `base_sha` is the tip of the base branch. The engine's deletion handling in `engine/pr-diff/src/binding.rs` already separates the two.

The engine can already fetch one file at an exact commit (`boss_github::contents::fetch_repo_file_bytes`) and resolve a merge base (`boss_github::compare::fetch_merge_base`). Its existing file reader, `PrFileReader`, serves pages sized for an agent, for one session at a time, at the head commit only.

## Alternatives considered

The choice to build rather than adopt was made by the repo owner after a survey. The licence, platform and maintenance claims that this design depends on were rechecked on 2026-12-16 against the upstream repositories.

### Rendering: a text view per document

[Roga](https://github.com/tmarkovski/roga) (Apache-2.0) shows diffs in an `NSTextView` using TextKit 1. It gets selection, copying, find and VoiceOver from AppKit, which a custom view must build.

Rejected for three reasons. Side-by-side needs two text views kept in step, or a layout that text containers do not offer. Content between lines, which later annotations need, works against a continuous text flow. And [Roga's own measurements](https://github.com/tmarkovski/roga/blob/main/docs/decisions/0009-diff-view-uses-textkit-1.md) favour self-drawn rows for size: on a 1.29-million-line diff, the text views spent 1.1 s building text and used about 480 MB, against 1 ms and 273 MB for self-drawn rows. Roga accepted that because it shows selected files rather than the whole diff, and it names self-drawn rows as the faster option otherwise.

The price is real: selection, copy, keyboard control and accessibility become our code, and have their own plan entry that must land before Boss switches.

### Rendering: `NSTableView` with self-drawn rows

This was the closest alternative, because AppKit would supply row reuse and floating headers. A throwaway program compared it with a custom view on the 207,692-line patch, using two row heights.

| Measure                                        | `NSTableView` | Custom view          |
| ---------------------------------------------- | ------------- | -------------------- |
| Setup                                          | 29 ms         | 27 ms                |
| Full-viewport redraw, median / 95th percentile | 16 / 22 ms    | 15 / 21 ms           |
| Reported document height                       | 3,831,892 pt  | 3,776,256 pt (exact) |
| Rows drawn per step                            | 74            | 75                   |

Speed does not separate them. Geometry does: the table asked for only 602 of 207,692 heights at first and estimated the rest, so its height was wrong by 55,636 points and would shift as rows were measured. Scroll-to-file, keeping the top line when switching modes, and later inserted content all need exact positions. Selection across rows would also have to bypass the table's own row selection.

### Rendering: existing components

- `gitdiff` (MIT) draws one SwiftUI `Text` per line in a non-lazy stack, which the requirements rule out.
- STTextView is not under a permissive licence.
- Runestone (MIT) requires macOS 26 for AppKit.
- CodeEditTextView (MIT, macOS 13) is an editor view for one document. It is a useful reference for line reuse but has no side-by-side or diff-row concept.
- GitUp is GPL-3, so nothing may be copied from it.

### Rendering: web view with `@pierre/diffs`

Its output is the quality yardstick. Rejected because the requirement is a native view, and it would add a browser process and a script bundle to every host.

### Highlighting: regular expressions or an editor framework

Line-based regular expressions need no grammars and cannot track a string or comment opened on an earlier line, which is the failure this design most needs to avoid. Highlightr and Splash fit no better: the survey found the first unmaintained and the second limited to Swift. Neon manages incremental re-highlighting of edited text; a read-only view never edits, so it would add a dependency with nothing to do.

### Dependencies: SwiftPM, through Boss or a second manifest

Adding tree-sitter to Boss's manifest would make a standalone library depend on Boss. A second manifest would add another package resolution to every Bazel analysis of the Swift graph, in exchange for a handful of C files and one Swift target. Pinned source archives with Bazel build files match how mono already brings in `mermaid` and the Bun runtimes.

### Full contents: reading local checkouts

Boss could read blobs from a local repository instead of GitHub. Rejected because a pull request's head and merge base are not guaranteed to be present locally, so a network path would be needed anyway, and the engine's GitHub path already has retry and traffic-pause handling.

### Computing diffs: git or a C library

Running `git diff --no-index` would need a git installation and a process per file. A C diff library would add a dependency for a small, well-understood algorithm. Swift's `difference(from:)`, which this design also uses for changed words, is fast enough on lines once its worst case is bounded, as described in [Inputs](#inputs).

## Chosen approach

### Package layout

| Path under `lib/swift/diff-viewer/` | Contents                                                                              | May depend on                |
| ----------------------------------- | ------------------------------------------------------------------------------------- | ---------------------------- |
| `Sources/DiffModel`                 | Parser, line diff, addresses, row projections, height index, changed words, protocols | Foundation                   |
| `Sources/DiffHighlighting`          | tree-sitter highlighter, cache, hunk-only rules                                       | `DiffModel`, tree-sitter     |
| `Sources/DiffViewer`                | AppKit view, SwiftUI wrapper, themes                                                  | `DiffModel`, AppKit, SwiftUI |
| `Demo`                              | Capture and benchmark command-line tool                                               | All three                    |
| `Tests/<module>`                    | Tests for each module                                                                 | That module                  |

`DiffViewer` does not depend on `DiffHighlighting`. The host passes a highlighter in, so a host that wants no highlighting does not link the grammars, which measured about 10 MB of compiled code.

Visibility is limited to the library's own packages plus `//tools/boss/app-macos:__pkg__` when Boss adopts it. Every package enables `swift.treat_warnings_as_errors`, Swift 6 mode and complete strict concurrency, matching `Sources/PaneLayout`. The test and demo targets set `minimum_os_version = "14.0"`. Boss itself builds for macOS 15, so only those targets prove the lower floor.

In CI, `//lib/swift/...` is excluded from the Linux selections and added to the macOS step, including the script that decides whether a pull request needs that step.

### Public API

The names below fix responsibilities; signatures may be refined during implementation.

```swift
// DiffModel
public struct DiffDocument: Sendable {
    public init(patch: Data)                 // whole multi-file patch
    public init(files: [DiffFileInput])      // one source per file, plus metadata
}
public struct DiffFileInput: Sendable {
    public var oldPath: String?, newPath: String?
    public var status: DiffFileStatus
    public var source: DiffFileSource
}
public enum DiffFileSource: Sendable {
    case patch(String)                       // hunks only
    case patchWithBase(String, base: Data)   // new side is derived from the base
    case contents(old: Data?, new: Data?)    // diff is computed; nil means absent on that side
    case unavailable(message: String, canCompute: Bool)  // canCompute: ask the provider for both sides
}
public protocol DiffContentProvider: Sendable {
    // Asked for the old side of a file with a patch, and for both sides when the diff must be computed.
    func contents(for file: DiffFileID, needing: DiffSides) async throws -> DiffFileContents
}
public protocol SyntaxHighlighting: Sendable { /* file or hunk text in, per-line spans out */ }

// DiffViewer
public struct DiffView: NSViewRepresentable {
    public init(document: DiffDocument, mode: DiffMode, theme: DiffTheme,
                highlighter: (any SyntaxHighlighting)?, contents: (any DiffContentProvider)?,
                scrollTarget: Binding<DiffFileID?>, onVisibleFileChange: ((DiffFileID) -> Void)?)
}
```

`init(files:)` exists because per-file hunks without headers are a common shape from hosting APIs, and making callers invent headers would move path-quoting bugs into every host. The host keeps its own file list and drives the view through `scrollTarget` and `onVisibleFileChange`.

### Inputs

Every input becomes the same line records, so drawing, selection and addressing do not know where a diff came from. Files in one document may use different inputs.

| The host has          | What the library does                                                     | What the user gets                            |
| --------------------- | ------------------------------------------------------------------------- | --------------------------------------------- |
| A patch               | Parses it                                                                 | The diff, with cautious hunk-only colour      |
| A base file and patch | Checks the patch against the base, then applies it to derive the new file | The diff, with full-file colour on both sides |
| Two files             | Computes the diff, with three lines of context                            | The same, and no patch is needed              |

**Base file and patch.** Every context and deleted line must match the base at its line number. If one does not, the base is rejected for that file and the patch is shown as if it had come alone. A complete patch for an added or deleted file already contains the whole file, so no base is needed.

**Two files.** Lines are compared by their exact bytes. Each distinct line becomes an integer, the common start and end are trimmed, and lines that occur exactly once on both sides split the rest into smaller gaps. Each gap is compared with `difference(from:)`.

A gap of more than 4,000 lines, counting both sides, is shown as fully replaced. That is still a correct diff, only a longer one, and it bounds the cost. A throwaway program on an M2 Max, without the trimming and splitting steps, shows why a bound is needed:

| File pair                                                                           | Time to compute |
| ----------------------------------------------------------------------------------- | --------------- |
| Six heavily edited mono source files, up to 2,982 lines, 636 to 1,008 changed lines | 4 to 12 ms      |
| Generated, 3,000 lines, one line in ten changed                                     | 5 ms            |
| Generated, 3,000 lines, every line changed                                          | 168 ms          |
| Generated, 10,000 lines, every line changed                                         | 1,782 ms        |

`DiffDocument` does this work when it is created, so hosts create it off the main thread. If either file is not UTF-8 text, the file shows a message instead of a diff.

### Model and addressing

The patch is kept once as UTF-8 bytes; a file given as contents keeps its two sides' bytes instead. Each line record holds its kind, a byte range into one of those buffers, and its old and new line numbers. Text becomes a `String` only when a line is drawn, copied or compared. In the prototype, reading and indexing 207,692 lines took about 7 ms and 20 MB, including the 9.7 MB patch.

| Address           | Made of                                           |
| ----------------- | ------------------------------------------------- |
| `DiffFileID`      | Old path and new path                             |
| `DiffHunkID`      | File, old start and count, new start and count    |
| `DiffLineAddress` | File, side (old or new), line number on that side |

Addresses come from the diff's content, never from row or array positions, so they survive a mode switch, a collapsed file and a re-parse of the same patch. A context line has an address on each side. An address can also name a line that the diff does not show.

The parser never silently shortens a diff. A file whose hunk counts do not match its content is kept as an error section with the raw text available to copy, and parsing resumes at the next file.

### Rows, layout and drawing

Two projections turn the line records into rows. Unified lists deletions, then additions. Side-by-side pairs them by position within a change and fills the shorter side. Both refer to the same records, so no text or highlighting is duplicated.

The height index stores the exact offset of every row, per file, with file offsets above that. Changing one file's rows rebuilds only that file's offsets plus the file table. File and hunk headers differ in height from code rows, so variable height is exercised from the first version.

One flipped `NSView`, sized to the full document inside an `NSScrollView`, draws only the rows that meet the requested rectangle, using CoreText. Laid-out lines for the viewport plus one viewport of overscan on each side are kept in a small cache. Side-by-side draws both columns in one row, so they cannot drift apart. The current file header is a separate overlay that stays at the top.

Lines are not wrapped. All rows share a horizontal offset. A line longer than 4,096 UTF-16 units is drawn up to that length with a visible marker, and copying returns the whole line. This is needed in practice: the larger benchmark patch contains a 76,797-character line.

### Changed words

Within one change, the first deleted line is compared with the first added line, the second with the second, and so on. Lines are split into identifiers, numbers, whitespace and single punctuation characters, and compared with Swift's `difference(from:)`.

Nothing is marked when fewer than 40% of the non-whitespace characters match, because marking almost everything says less than the line background does. Lines over 1,000 characters are skipped, since the algorithm's cost grows with the product of length and difference. Ranges are computed off the main thread for visible hunks and cached.

### Highlighting with full contents

```mermaid
flowchart TD
    A[File near viewport] --> B{Contents from input or provider?}
    B -- no --> F[Hunk-only path]
    B -- yes --> C{Every hunk line matches?}
    C -- no --> F
    C -- yes --> D[Parse each side in full]
    D --> E[Old side colours deletions; new side colours the rest]
    F --> G[Line-local colour or plain text]
```

The invariant is that **colour comes only from text proven to be the text in the patch**. Before full contents are used, every context and deleted line is compared with the old side at its line number, and every context and added line with the new side. One mismatch rejects that side's contents for the file. When only the old side is supplied, the new side is derived from it and the patch after the same check. Two files given as input need no check, because the diff was computed from them. A host that fetches the wrong commit therefore gets cautious colour instead of confidently wrong colour, and the view reports the rejection so the mistake is visible.

Each accepted side is parsed whole, so strings, comments and Markdown fences opened far above a hunk are handled correctly. Captures become compact per-line spans. Markdown runs the block grammar, then the inline grammar on the ranges the block grammar identifies; fenced code in a supported language is highlighted one level deep.

Parsing runs in a background actor, for files near the viewport first, and stops when the document changes. Results are cached in memory by content hash and language, limited to 64 MB, least recently used first. A side over 2 MB uses the hunk-only path.

Plain text is drawn immediately. Arriving colour repaints visible rows and never changes a height or the scroll position.

A file with no patch is the one case where arriving contents add rows. Its message is replaced by the computed diff, only that file's offsets are rebuilt, and the line at the top of the viewport stays where it is.

### Highlighting with hunks only

A hunk can begin inside a string, comment or fence that started earlier, and nothing in the hunk says so. A parser then treats the closing delimiter as an opening one and inverts everything after it. The rule for this path is that **a guess about one line may not colour another line**:

1. Each side of each hunk is parsed alone, and a capture that spans a line break is dropped.
2. A hunk containing any multi-line delimiter for its language is left plain. The lists include `"""` and `'''` for Python and Starlark, `"""` for Swift, `/*` and `*/` for Rust, Swift and TypeScript, backticks for TypeScript, raw-string openers for Rust, and fences for Markdown.
3. A Rust line with an unbalanced `"` leaves the hunk plain, because ordinary Rust strings may span lines.
4. Text inside a parse-error region is left plain. If such regions cover more than 20% of a hunk, the whole hunk is plain.

One gap remains. A hunk wholly inside a long comment or docstring, with no delimiter in view, can show stray keyword colour when its prose happens to parse. That is mild, because it stays within each word, and rule 4 removes most of it.

The path is accepted when, across the fixture files for every language, at least 98% of the characters it colours have the same colour as in the full-file path. Characters it leaves plain do not count against it: missing colour is acceptable, and wrong colour is not. The fixtures include hunks that start inside every multi-line construct above.

### Grammars and dependencies

The versions below were downloaded and checked. All are permissively licensed, ship a generated `parser.c`, and use grammar ABI 14 or 15; the 0.25 runtime accepts 13 to 15.

| Component                  | Version                    | Licence      | Compiled size |
| -------------------------- | -------------------------- | ------------ | ------------- |
| tree-sitter runtime        | 0.25.10                    | MIT          | 0.1 MB        |
| swift-tree-sitter          | 0.25.0                     | BSD-3-Clause | not measured  |
| Rust                       | 0.24.2                     | MIT          | 1.1 MB        |
| Swift (alex-pinkus)        | 0.7.4, generated-files tag | MIT          | 4.2 MB        |
| TypeScript and TSX         | 0.23.2                     | MIT          | 2.8 MB        |
| Python                     | 0.25.0                     | MIT          | 0.4 MB        |
| YAML                       | 0.7.2                      | MIT          | 0.2 MB        |
| Markdown, block and inline | 0.5.4                      | MIT          | 0.8 MB        |
| Starlark                   | 1.3.0                      | MIT          | 0.3 MB        |

- The runtime stays on 0.25 because swift-tree-sitter 0.25.0 accepts only that minor version, although newer runtimes exist.
- The TypeScript highlight query covers only what TypeScript adds, so it is combined with the query from tree-sitter-javascript (MIT). JavaScript files use the TSX grammar.
- Queries are compiled in as generated Swift source. Command-line tools have no resource bundle, and a missing bundle would otherwise be a runtime failure.
- The archives' licence texts ship with the library for any host to redistribute.

### Performance targets

Two real patches from mono's public history are the benchmarks.

| Patch              | How to produce it                                                                         | Size                               |
| ------------------ | ----------------------------------------------------------------------------------------- | ---------------------------------- |
| Large pull request | `jj diff -r e9ebb53618cf --git` ([mono#4984](https://github.com/spinyfin/mono/pull/4984)) | 6,387 lines, 30 files, 265 KB      |
| Stress             | `jj diff --from 4c5008cd29e6 --to 1b3b742cf66e --git`                                     | 207,692 lines, 1,153 files, 9.7 MB |

Targets apply to an optimised build on an Apple M2 Max with a 1400 by 1000 point viewport. They are goals, not results.

| Measure                                                                | Large pull request | Stress        |
| ---------------------------------------------------------------------- | ------------------ | ------------- |
| Patch bytes to first drawn frame                                       | 50 ms              | 300 ms        |
| Longest main-thread block while opening                                | 16 ms              | 16 ms         |
| Main-thread time per scroll step, 95th percentile / worst              | 4 / 8 ms           | 4 / 8 ms      |
| Jump to any file, full viewport redrawn                                | 25 ms              | 25 ms         |
| Visible 3,000-line file coloured after contents arrive, grammar loaded | 100 ms             | 100 ms        |
| Added memory, uncoloured                                               | 30 MB              | 100 MB        |
| Highlight cache                                                        | at most 64 MB      | at most 64 MB |

A scroll step exposes an eighth of the viewport, and 8 ms is one frame at 120 Hz. The prototype spent 0.16 to 0.20 ms per row on layout and drawing with eight colours per line, so an eighth of a viewport costs roughly 2 ms and a full redraw 15 to 22 ms. That gap is why the overscan cache exists and why jumps have their own target.

Computing a diff from two 3,000-line files with one line in ten changed should take at most 25 ms, off the main thread. The prototype's 5 ms excludes building line records.

The highlighting target rests on a C program using the same grammars. It excludes the Swift wrapper's overhead, so it is a lower bound.

| File                | Parse   | Run highlight query | Compile query, once |
| ------------------- | ------- | ------------------- | ------------------- |
| Rust, 2,985 lines   | 7.7 ms  | 4.3 ms              | 13 ms               |
| Swift, 2,996 lines  | 19.5 ms | 7.6 ms              | 115 ms              |
| Python, 2,034 lines | 10.3 ms | 5.2 ms              | 4 ms                |

The demo's benchmark mode measures all of this from a window that is never presented and writes JSON. Results for both patches are recorded with the change that adds it and rerun when highlighting is connected. CI does not assert times, because shared machines make them unreliable. It asserts work done on a generated patch of the same size: rows laid out per step, and no parsing on the main thread. An unpresented window cannot show compositor stalls, so the Boss adoption change also includes a check in a real window.

### Boss adoption

`PRDiffView` keeps its header, refresh action, states and file list. Only the body that draws patches changes, which covers both surfaces at once. Selecting a file scrolls the new view to it instead of replacing the content.

**Switch.** `native_diff_viewer` is an engine-registered flag, like Boss's other runtime switches, and defaults on. Mono's policy is that ordinary improvements ship live with an off switch. The app reads it on each render, so toggling it swaps open surfaces immediately, without a release or restart. The old drawing code is not modified while it remains the fallback.

**SwiftPM build.** `swift run Boss` cannot see a Bazel library. The new view is compiled under `#if canImport(DiffViewer)`, as `ContentView.swift` already does for GhosttyKit, and that build keeps the old viewer. Bazel is the supported build, so this costs nothing that ships.

**Full contents.** A new read-only engine request, `get_pr_file_contents`, returns the requested sides of one file for a snapshot identified by pull request, base commit and head commit.

- The old side is read at the **merge base** of those commits, and at the previous path for a rename. The new side is read at the head commit.
- For a file with a patch, Boss requests only the old side and the library derives the new one. This halves the GitHub calls for a modified file. Added and deleted files with a patch need no request.
- For a file whose patch is too large or incomplete, Boss requests both sides and the library computes the diff. These files show only a message today. Their header says the diff was computed from file contents, because hunk boundaries can differ from GitHub's. A file with no text patch keeps its message and is not requested.
- A missing side carries a reason: absent, not text, or over the size limit. A file over the limit keeps its message.
- The service reuses the crate's transport, retry and traffic-pause handling. It is separate from `PrFileReader`, whose paging and single tracked session exist to record what an agent has read.
- A modified or renamed file with a patch needs one GitHub call, and a file whose diff must be computed needs at most two, plus one merge-base lookup per snapshot. Requests are made only for files near the viewport, and commits are immutable, so cached results never go stale.
- Limits are set from measured traffic, not chosen here. The engine entry measures file sizes before fixing the size limit and cache bound. The Boss provider entry measures requests during cold start, reconnect, a cold open of mono#4984, a fast scroll and a file-list jump before fixing the in-flight limit and deadline. Each pull request states the observed peak and its margin, and shows that normal use never trips the limit.
- Files beyond the in-flight limit wait in a queue, nearest to the viewport first. A retryable rejection or timeout is retried with backoff while the file stays near the viewport. The file shows hunk-only colour, or its message when it has no patch, in the meantime and if retries run out. Neither case shows an error dialog.
- `pr_file_contents_rpc` is its kill switch, default on. With it off, the viewer uses the hunk-only path, and files without a patch keep their message.

Reading at `base_sha` instead would look right on most pull requests and fail once the base branch moves. The line check would catch it, and the visible symptom would be lost colour, so end-to-end verification must include such a pull request.

### Hidden context

Unchanged lines the patch omitted can be opened without mutating the hunks, so added and removed counts, moved-code detection and changed-word ranges stay put. Each file keeps a `DiffFileExpansion`: verified old and new sides split into lines, plus how far each gap has been opened. Gaps sit before the first hunk, between hunks, and after the last, and a row of kind `contextGap` names how many lines remain. Offers are 20 more from the hunk above, 20 more from the hunk below, or all of them; 20 or fewer remaining offers only all. Revealed lines are `expandedContext` rows with old and new numbers from the file. A fully open gap between hunks omits the following hunk header so the run is continuous. `-` and the file header's "Hide extra context" control restore the original hunks. Only that file's rows are rebuilt; the line under the sticky header and the selection are remapped by address.

The hidden text is never guessed. `DiffContextContents.make` checks UTF-8, a 2 MiB cap, and that every hidden old line equals the hidden new line. A missing, oversized or mismatched base omits the control. While the old side is in flight the gap row says the file is loading. The viewer asks `DiffContentProvider` for the old side of every expandable text file, including languages with no highlighter, because expansion needs the file even when colour does not. Complete added and deleted patches already show every line and have no gaps. Boss already supplies that old side for PR diffs, so no new engine request is required.

Keys: `=` / `+` open 20 more lines at the nearest gap, `*` the rest of that gap, `-` restores the file. VoiceOver reads the remaining count and the offers; pressing the gap row shows all of them.

### Future extensibility

Line picking, marks, line wrapping, expanding unchanged context and inline host content between lines are built; find-in-diff remains a future addition.

Line picking and marks are built and attach at these points:

| Need                | What supports it                                                                                                                                                         |
| ------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Anchor a comment    | `DiffLineAddress` names a file, side and line independent of layout; a `DiffLineRange` is two addresses on one side; `DiffHunkID` detects that a hunk changed            |
| Exact text          | `DiffPickedLines` carries the range, the exact content of both end lines and the first line's hunk identity                                                              |
| Marks in the gutter | Gutter drawing looks marks up by address, so they survive collapsing, mode switches and wrapping; each has an identifier, symbol, accessibility label and optional count |
| Public API          | `DiffView` takes an optional `pickedRange` binding, `onPickedLinesChange`, `marks` and `onMarkClick`; `DiffNSView` exposes the same operations and no row index          |

Pointing at a line shows an add button; clicking picks the line, dragging in the gutter or Shift-clicking extends it, and Escape clears it. `j` and `k` move a visible gutter cursor (announced to VoiceOver), `s` switches sides in side-by-side view, `x` and `X` pick and extend from the keyboard, `m` and `M` move between marks, and VoiceOver exposes pick/extend and mark actions on each row. With no host supplied picking or marks, the viewer reserves no gutter and draws as before.

Inline host content is built as the first inserted row kind. A host gives a stable identifier, a `DiffLineAddress` or a `DiffLineRange`, and a SwiftUI view (or an `NSView`). The row is `inlineContent`, holding the items addressed to the line row it follows; a range is anchored below its last line, and items for one line keep the host's order. The viewer never interprets the view. It measures the view at the column width and stores the height in the same per-file height index, so a growing text field or streaming answer rebuilds only its own file's offsets. The row at the top of the viewport is anchored by address, so a height change leaves the line being read and the hosted view in place. Hosted views are kept by identifier, so scrolling, unified/side-by-side switches, expansion and a replacement document preserve their focus, text, cursor and selection. A new document reports identifiers whose line is known to be gone; a line outside the patch's hunks whose file contents have not arrived is unknown, so its content is kept and is not reported missing until contents arrive. It never snaps content to a nearby line. Side by side, an item sits under its side and the row is as tall as the taller side; content is measured at its column width rather than its unconstrained ideal width, so AppKit content that still needs more than its code column makes the row span both columns while wrapping text stays under its side. Keys go to the hosted view while it has focus, Escape returns to the diff, VoiceOver reads the hosted view immediately after its line, and selection/copy skip it. Collapsing a file hides its content and the file header draws a bubble indicator. With no content, the projection has no inserted rows and no extra layout, drawing or memory.

The remaining addition would build on these parts:

| Addition     | What already supports it                                                                                                                                       | What would be new                                                                                                    |
| ------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| Find-in-diff | Text is held as searchable bytes with a range per line; a match becomes a `DiffLineAddress`, which already maps to a row in either mode and can be scrolled to | Background search, match backgrounds drawn like changed words, opening a collapsed file that has a match, a find bar |

Line wrapping is also built; its remaining work is measuring wrapped heights off the main thread. A side-by-side row already takes the taller of its two sides.

Expanding context is another reason to accept file contents: with a patch alone, the hidden lines are unknown and the control would not appear.

Three rules keep this open. The projections, not the drawing code, decide which rows exist. No public API exposes a row index. The drawing code takes every row's height from the height index and never assumes that one line is one fixed-height row.

### Delivery order

The library's model comes first. Three lines of library work then run in parallel: the view (projections, unified, selection, side-by-side), highlighting (grammars, full-file, hunk-only), and diffs built from file contents. They meet when highlighting and the contents provider are connected to the view. The engine's contents request depends on nothing and can start at any time.

The view entries are sequential because they edit the same drawing code. The benchmark and highlighting-connection entries may run together but overlap in the view and demo; the benchmark lands first, and the other forward-ports onto it and reruns the numbers.

Boss switches only after the benchmark results exist and highlighting is connected, so the default viewer is never a step down. That gate covers the library alone. Faults in the joined path, such as wrong commits, renames or stale snapshots, can appear only in the last entry, which is why it verifies against a real engine and real pull requests.

## Risks / open questions

The technical choices below are resolved. The breakdown has 14 entries: the 13 the repo owner approved on 2026-12-16, plus one for the inputs added by Decision S1. The new total requires repo owner approval before implementation tasks are created.

- **Swift and C interop under Bazel is unproven here.** The grammars compile with plain `clang` and load in the runtime. Building swift-tree-sitter against a Bazel-built runtime has not been tried. The grammar entry exists to settle that early, in parallel with the view. If the wrapper does not build cleanly, the fallback is calling the C API from `DiffHighlighting`, which needs only a small part of it.
- **Selection and accessibility are hand-built.** This is the main cost of not using a text view. If VoiceOver support falls short, Boss's off switch restores the current viewer.
- **Wrapper overhead may be large.** Swift-side query handling could cost several times the C figures. The 100 ms target allows more than three times the slowest file in the table above. Work is off the main thread, so a miss delays colour and does not stall scrolling.
- **App size grows by about 10 MB**, of which the Swift grammar is 4.2 MB. This is accepted because Swift is a required language.
- **Contents requests use GitHub quota.** Scrolling through all of a 50-file pull request costs at most 51 calls the first time when every file has a patch, and one more for each file whose diff must be computed. The in-flight limit bounds how many run at once, and the kill switch stops them.
- **A computed diff can differ from GitHub's.** Both are correct, but hunks may fall in different places. Boss prefers GitHub's patch whenever there is one and labels computed diffs.
- **Grammar updates can break queries.** Versions are pinned, and the grammar test compiles every query, so a bad update fails in CI rather than showing up as missing colour.

## Proposed implementation task breakdown

Breakdown size: 14 entries (14 in-scope, 0 deferred) — The change spans three areas (a new Swift library with model, rendering and highlighting parts, one engine request, and the Boss app), and each entry is one reviewable capability. The repo owner approved 13 entries on 2026-12-16, then asked in review for the library to accept two files, or a base file and a patch. That input work is the one added entry, because it is a separate algorithm with its own tests, and the original sequence is otherwise retained. Repo owner approval of the new total is required before implementation tasks are created. Success is measured by a standalone build and demo without Boss, meeting the named performance and highlighting accuracy targets, and both Boss diff surfaces using the library with syntax highlighting and side-by-side views. These capabilities do not exist today.

### Add the diff model and patch parser as a standalone Swift package

Create `lib/swift/diff-viewer/` with the `DiffModel` module: an immutable, `Sendable` document parsed from a multi-file unified diff or from per-file hunk text plus metadata, with stable file, hunk and line addresses. Wire the new `lib/swift/` tree into CI in the same change, because without it the Linux step would try to build Swift and no macOS step would run these tests. No UI and no highlighting.

Task kind: project_task

Major deliverables:

1. `DiffModel`: parser for both patch shapes, whole multi-file patch and per-file hunks, storing the patch as one UTF-8 buffer with per-line byte ranges; file, hunk and line addresses as defined in the design; malformed input yields a per-file error section, never a crash or a silently shortened diff.
2. CI coverage for `//lib/swift/...`: excluded from the Linux build, Clippy and test selections, added to the macOS build and test step and to the roots that decide whether that step runs.
3. Parser tests: renames, adds, deletes, mode-only and binary entries, CRLF, missing final newline, quoted paths, hunk-count mismatch, and a generated 200,000-line patch.

Likely changed files:

- `lib/swift/diff-viewer/README.md`
- `lib/swift/diff-viewer/Sources/DiffModel/BUILD.bazel`
- `lib/swift/diff-viewer/Sources/DiffModel/*.swift` (5 files)
- `lib/swift/diff-viewer/Tests/DiffModel/BUILD.bazel`
- `lib/swift/diff-viewer/Tests/DiffModel/*.swift` (3 files)
- `.buildkite/steps/bazel-build-test.sh`
- `.buildkite/steps/mac-app-build.sh`
- `.buildkite/steps/mac_app_build_decision.py`
- `.buildkite/steps/tests/clippy_gate_test.py`
- `.buildkite/steps/tests/mac_app_build_decision_test.py`
- `.buildkite/README.md`

Estimated size: ~17 files / ~1250 changed lines

Reasoning: Pure logic with a wide input space, plus small CI edits whose existing tests pin the exact target lists. Delivers "standalone library with no Boss dependency" through an independent model and CI coverage.

Scope: in-scope

Effort: medium

Dependencies: none

### Add unified and side-by-side row projections with changed-word ranges

Add the pure layout logic both views share: projections that turn one document into unified or side-by-side rows, an exact variable-height index, and word-level change ranges for paired lines. Everything is testable without a window.

Task kind: project_task

Major deliverables:

1. Unified and side-by-side projections over the same line records, with a mapping from any line address to its row in either mode.
2. A height index giving exact row offsets and point-to-row lookup for rows of different heights, with single-file updates that do not rebuild the document.
3. Changed-word ranges for paired deleted and added lines, computed on demand with the similarity and length limits in the design.

Likely changed files:

- `lib/swift/diff-viewer/Sources/DiffModel/*.swift` (4 files)
- `lib/swift/diff-viewer/Sources/DiffModel/BUILD.bazel`
- `lib/swift/diff-viewer/Tests/DiffModel/*.swift` (4 files)

Estimated size: ~9 files / ~950 changed lines

Reasoning: Self-contained algorithms; correctness of the index and mappings carries every later rendering entry. Supports "A fast, syntax-highlighted native macOS diff viewer" through shared rows and exact positions for drawing and navigation.

Scope: in-scope

Effort: medium

Dependencies: Add the diff model and patch parser as a standalone Swift package

### Build diffs from two files or from a base file and a patch

Let a host give the library two files, or a base file and a patch, instead of a patch alone. Two files are compared to produce the diff; a base file and a patch produce the full new file. Both give highlighting the complete text of each side. Implements Decision S1. No UI.

Task kind: project_task

Major deliverables:

1. A line diff of two files that produces the same line records as the parser, with three lines of context, correct output for every input, and the gap limit in the design that bounds the cost of rewritten files.
2. `DiffFileSource`, so each file in a document may be a patch, a base file and a patch, two files, or a message. For a base file and a patch, every context and deleted line is checked against the base before the new file is derived, and a base that does not match is rejected; added and deleted files need no base.
3. Tests: applying a computed diff to the old file reproduces the new file for generated and real file pairs; missing final newline, CRLF, empty and absent sides, non-text input, a mismatched base, and a fully rewritten file within the gap limit.

Likely changed files:

- `lib/swift/diff-viewer/Sources/DiffModel/*.swift` (4 files)
- `lib/swift/diff-viewer/Tests/DiffModel/*.swift` (3 files)
- `lib/swift/diff-viewer/README.md`

Estimated size: ~8 files / ~750 changed lines

Reasoning: Self-contained algorithms with a strong round-trip test; the care goes into line endings, absent sides and the cost bound. Supports "A fast, syntax-highlighted native macOS diff viewer" by showing diffs that arrive without a patch and by supplying both full sides for exact colour.

Scope: in-scope

Effort: medium

Dependencies: Add the diff model and patch parser as a standalone Swift package

### Render unified diffs in an AppKit view with a standalone demo and capture tool

Add the `DiffViewer` module: a custom AppKit document view that lays out and draws only visible rows, its SwiftUI wrapper, and a command-line demo that renders any patch file to PNG without Boss and without presenting a window.

Task kind: project_task

Major deliverables:

1. Unified view: line-number gutter, change backgrounds, changed-word highlights, file and hunk headers, a file header that stays visible while scrolling, collapsible files, light and dark themes.
2. Public `DiffView` (SwiftUI) and `DiffNSView` (AppKit) with scroll-to-file and visible-file reporting, built for macOS 14.
3. `//lib/swift/diff-viewer/Demo:diff_viewer_demo`, which captures a patch file in either appearance to PNG from a window that is never presented.

Likely changed files:

- `lib/swift/diff-viewer/Sources/DiffViewer/BUILD.bazel`
- `lib/swift/diff-viewer/Sources/DiffViewer/*.swift` (8 files)
- `lib/swift/diff-viewer/Demo/BUILD.bazel`
- `lib/swift/diff-viewer/Demo/*.swift` (2 files)
- `lib/swift/diff-viewer/Tests/DiffViewer/BUILD.bazel`
- `lib/swift/diff-viewer/Tests/DiffViewer/*.swift` (2 files)
- `lib/swift/diff-viewer/README.md`

Estimated size: ~16 files / ~1450 changed lines

Reasoning: The central rendering work: virtualised drawing, horizontal scrolling, sticky headers and theming in Swift 6 strict concurrency. Delivers "native macOS diff viewer lives in mono as a standalone library" through the AppKit view and independent demo.

Scope: in-scope

Effort: large

Dependencies: Add unified and side-by-side row projections with changed-word ranges

### Add text selection, copy, keyboard control and accessibility to the diff view

A self-drawn view gets none of these from AppKit, and the viewer Boss has today already allows text selection, so they are required before Boss can switch.

Task kind: project_task

Major deliverables:

1. Mouse and keyboard selection across lines and files; copy yields source text without gutter numbers or change markers, including the full text of visually clipped lines.
2. Keyboard scrolling plus next and previous file and hunk commands.
3. VoiceOver elements for visible rows that state line number, change kind and text.

Likely changed files:

- `lib/swift/diff-viewer/Sources/DiffViewer/*.swift` (6 files)
- `lib/swift/diff-viewer/Tests/DiffViewer/*.swift` (3 files)
- `lib/swift/diff-viewer/Demo/DemoOptions.swift`

Estimated size: ~10 files / ~950 changed lines

Reasoning: Well-understood AppKit behaviour, but hand-built on top of custom drawing. Makes "Boss uses it for its diff views" viable by preserving selection and adding keyboard and accessibility support.

Scope: in-scope

Effort: medium

Dependencies: Render unified diffs in an AppKit view with a standalone demo and capture tool

### Add the side-by-side view

Render the side-by-side projection in the same AppKit view, so both columns are drawn by one row and can never scroll out of step. Switching modes keeps the line at the top of the viewport.

Task kind: project_task

Major deliverables:

1. Two-column drawing with a gutter per side, filler for unpaired lines, and one shared horizontal offset.
2. Runtime mode switch that keeps the top visible line and the collapsed files.
3. Selection restricted to the column where it began, and copy from that side only.

Likely changed files:

- `lib/swift/diff-viewer/Sources/DiffViewer/*.swift` (7 files)
- `lib/swift/diff-viewer/Tests/DiffViewer/*.swift` (2 files)
- `lib/swift/diff-viewer/Demo/DemoOptions.swift`

Estimated size: ~10 files / ~850 changed lines

Reasoning: Uses the existing projection and view; the new parts are column geometry and side-aware selection. Delivers "native macOS diff viewer" with aligned old and new columns for reviewing changes.

Scope: in-scope

Effort: medium

Dependencies: Add text selection, copy, keyboard control and accessibility to the diff view

### Add benchmark mode and record the viewer against its performance targets

Add a benchmark mode to the demo that opens a patch, runs a scripted scroll and reports timings and memory as JSON, and record results on the two named real patches. CI checks amounts of work rather than elapsed time, so it stays reliable on shared machines.

Task kind: project_task

Major deliverables:

1. `diff_viewer_demo bench`: JSON report of parse time, time to first drawn frame, scroll-step and jump times, rows laid out per step, and memory footprint.
2. CI tests bounding rows laid out per step and main-thread work on a generated 200,000-line patch.
3. A results document for both benchmark patches in an optimised build; any missed target is fixed in this change or reported as missed.

Likely changed files:

- `lib/swift/diff-viewer/Demo/*.swift` (3 files)
- `lib/swift/diff-viewer/Demo/BUILD.bazel`
- `lib/swift/diff-viewer/Sources/DiffViewer/*.swift` (3 files)
- `lib/swift/diff-viewer/Tests/DiffViewer/ScrollWorkBoundsTests.swift`
- `lib/swift/diff-viewer/docs/performance.md`

Estimated size: ~9 files / ~700 changed lines

Reasoning: Small harness, plus whatever tuning the recorded numbers call for. Measures "A fast, syntax-highlighted native macOS diff viewer" against the named patches and performance targets.

Scope: in-scope

Effort: medium

Dependencies: Add the side-by-side view

### Build tree-sitter, its Swift wrapper and the language grammars with Bazel

Bring the highlighting dependencies in as pinned, checksummed source archives built by Bazel. They do not go through the SwiftPM manifest in `tools/boss/app-macos/`, so the library stays independent of Boss. Proves each grammar loads and its highlight query compiles.

Task kind: project_task

Major deliverables:

1. Pinned archives and build files for the tree-sitter runtime, swift-tree-sitter, and grammars for Rust, Swift, TypeScript and TSX, Python, YAML, Markdown (block and inline) and Starlark.
2. Highlight queries compiled into the binary as generated Swift source, so command-line tools need no resource bundle, with upstream licence texts included for redistribution.
3. A test that loads every grammar, checks its ABI against the runtime, compiles its query and highlights a short sample.

Likely changed files:

- `MODULE.bazel`
- `MODULE.bazel.lock`
- `third_party/tree_sitter/BUILD.bazel`
- `third_party/tree_sitter/*.BUILD` (3 files)
- `third_party/tree_sitter/grammar.bzl`
- `lib/swift/diff-viewer/Sources/DiffHighlighting/BUILD.bazel`
- `lib/swift/diff-viewer/Sources/DiffHighlighting/*.swift` (2 files)
- `lib/swift/diff-viewer/Tests/DiffHighlighting/BUILD.bazel`
- `lib/swift/diff-viewer/Tests/DiffHighlighting/GrammarTests.swift`

Estimated size: ~13 files / ~650 changed lines

Reasoning: Little code, but it is the one place where C sources, module maps and Swift interop under Bazel have to be made to work. Enables "syntax-highlighted" while preserving "no Boss dependency" through independently built grammars.

Scope: in-scope

Effort: medium

Dependencies: Add the diff model and patch parser as a standalone Swift package

### Highlight diff lines from full old and new file contents

Parse each side's complete file off the main thread, map the resulting colours onto diff lines, and cache them. Contents that do not match the patch are rejected for that file, so wrong contents can never colour a diff.

Task kind: project_task

Major deliverables:

1. A background highlighter that turns a whole file and language into compact per-line colour spans, including inline Markdown and fenced code in the supported languages.
2. Mapping of old-side spans to deleted lines and new-side spans to added and context lines, after checking every hunk line against the supplied contents.
3. An in-memory cache keyed by content and language with a fixed byte limit, request coalescing and cancellation.

Likely changed files:

- `lib/swift/diff-viewer/Sources/DiffModel/SyntaxHighlighting.swift`
- `lib/swift/diff-viewer/Sources/DiffHighlighting/*.swift` (6 files)
- `lib/swift/diff-viewer/Sources/DiffHighlighting/BUILD.bazel`
- `lib/swift/diff-viewer/Tests/DiffHighlighting/*.swift` (4 files)

Estimated size: ~12 files / ~1200 changed lines

Reasoning: Concurrency, text-encoding offsets and embedded languages, all of which fail as subtly wrong colour. Delivers "syntax-highlighted" with colours derived from verified complete file contents.

Scope: in-scope

Effort: large

Dependencies: Build tree-sitter, its Swift wrapper and the language grammars with Bazel

### Highlight hunk-only diffs without misleading colour

Add the path used when full contents are missing or rejected. It keeps only colour that a single line can justify and leaves a hunk plain when it contains a multi-line delimiter, as the design specifies.

Task kind: project_task

Major deliverables:

1. Hunk-only highlighting under the line-local rule, with per-language multi-line delimiter lists and parse-error suppression.
2. An agreement test that compares hunk-only colour with full-file colour on checked-in fixture files for every supported language and enforces the design's threshold.

Likely changed files:

- `lib/swift/diff-viewer/Sources/DiffHighlighting/*.swift` (3 files)
- `lib/swift/diff-viewer/Tests/DiffHighlighting/*.swift` (2 files)
- `lib/swift/diff-viewer/Tests/DiffHighlighting/Fixtures/*` (8 files)
- `lib/swift/diff-viewer/Tests/DiffHighlighting/BUILD.bazel`

Estimated size: ~14 files / ~900 changed lines

Reasoning: Simple rules; the effort is in the fixtures and in tuning against the agreement threshold. Delivers "syntax-highlighted" for patch-only inputs while bounding misleading colour.

Scope: in-scope

Effort: medium

Dependencies: Highlight diff lines from full old and new file contents

### Show syntax highlighting in the diff view with an optional contents provider

Connect the highlighter to the view. Text appears immediately in plain form and gains colour as results arrive; the host may supply file contents through an asynchronous provider, which is asked only for files near the viewport. A base file is enough when there is a patch, and two files are enough when there is not.

Task kind: project_task

Major deliverables:

1. The `DiffContentProvider` protocol and `SyntaxHighlighting` injection point in the public API. The viewer asks for the old side when a file has a patch and for both sides when its diff must be computed; the hunk-only path is the fallback for a missing, failed or rejected file.
2. Repainting of affected visible rows when colour arrives, with no layout change and no scroll movement, and cancellation when the document changes. A computed diff that replaces a file's message keeps the top visible line in place.
3. Demo options to open two files, a base file and a patch, or a patch with a directory of base files, used for captures of all supported languages in both colour paths and to record the time to compute a diff against its target.

Likely changed files:

- `lib/swift/diff-viewer/Sources/DiffModel/DiffContentProvider.swift`
- `lib/swift/diff-viewer/Sources/DiffViewer/*.swift` (7 files)
- `lib/swift/diff-viewer/Sources/DiffViewer/BUILD.bazel`
- `lib/swift/diff-viewer/Tests/DiffViewer/*.swift` (2 files)
- `lib/swift/diff-viewer/Demo/*.swift` (2 files)
- `lib/swift/diff-viewer/Demo/BUILD.bazel`
- `lib/swift/diff-viewer/README.md`

Estimated size: ~15 files / ~1050 changed lines

Reasoning: Integration of finished parts; the care goes into cancellation and repaint scope. Combines "fast" and "syntax-highlighted" by adding colour asynchronously without moving or blocking the view.

Scope: in-scope

Effort: medium

Dependencies: Add the side-by-side view, Build diffs from two files or from a base file and a patch, Highlight hunk-only diffs without misleading colour

### Serve full old and new file contents for pull request diffs from the engine

Add a read-only engine request that returns the old side, the new side or both for one changed file for a pull request snapshot. The old side is read at the merge base, and at the previous path for renames, because that is what GitHub's patches are relative to.

Task kind: project_task

Major deliverables:

1. `get_pr_file_contents` request and reply. The request names the sides it needs, so a file with a patch costs one GitHub call; the reply holds each requested side's text or a typed reason it is missing (absent, not text, too large).
2. A contents service in the existing PR-diff crate that reuses its GitHub transport, retry and traffic-pause handling, with the merge base resolved once per snapshot, single-flight fetches and a bounded in-memory cache. The per-file size limit and the cache bound are set from measured file sizes across recent pull requests, including mono#4984, with the observed peak and chosen margin stated in the pull request.
3. The `pr_file_contents_rpc` kill switch, default on; when off, no contents request reaches GitHub.

Likely changed files:

- `tools/boss/engine/pr-diff/src/file_contents.rs`
- `tools/boss/engine/pr-diff/src/file_contents/tests.rs`
- `tools/boss/engine/pr-diff/src/lib.rs`
- `tools/boss/engine/feature-flags/src/flags/pr_file_contents_rpc.rs`
- `tools/boss/protocol/src/types/pr_diff.rs`
- `tools/boss/protocol/src/wire/{requests,events,frontend_event_wire_tests}.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/{dispatch,background_confinement,pr_file_contents}.rs`
- `tools/boss/engine/app/src/app/read_admission/view.rs`
- `tools/boss/engine/pr-diff/BUILD.bazel`

Estimated size: ~16 files / ~1200 changed lines

Reasoning: Follows mono#4919, which added the existing PR diff request. File list checked against that change and current code: `client/src/replay.rs`, `frontend_event_kind.rs`, `read_admission/lane.rs` and the worker-policy files (including the tier-matrix tests) derive from `request_contract.rs` or the event type, do not mention the existing PR diff request, and were not edited by mono#4919, so they are not listed. Merge-base and rename handling need the care. Supports "Boss uses it for its diff views" with the exact file contents needed for reliable highlighting.

Scope: in-scope

Effort: medium

Dependencies: none

### Use the new diff viewer in Boss behind a runtime switch

Show the new viewer in both places Boss displays diffs, the navigator Diff tab and the pull request diff window, keeping the existing header, refresh and file list. The old viewer stays in the app and can be selected at runtime.

Task kind: project_task

Major deliverables:

1. An adapter from Boss's PR diff snapshot to the library's input, carrying Boss's placeholder text for files without a patch, and a unified/side-by-side control whose choice is remembered.
2. The `native_diff_viewer` switch, default on, which changes open diff surfaces immediately in either direction; `swift run Boss`, which cannot see the Bazel library, keeps the old viewer.
3. Captures of both surfaces with the switch on and off, a scrolling check in a presented window of an isolated Boss build, and tests for the adapter and the switch.

Likely changed files:

- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/app-macos/Sources/PRDiffView.swift`
- `tools/boss/app-macos/Sources/PRDiffNativeView.swift`
- `tools/boss/app-macos/Sources/PRDiffDocumentAdapter.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+FeatureFlags.swift`
- `tools/boss/app-macos/Sources/WorkNavigatorActivity.swift`
- `tools/boss/app-macos/Sources/BossMacApp.swift`
- `tools/boss/app-macos/Sources/BossPRDiffCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/PRDiffTests.swift`
- `tools/boss/app-macos/Tests/BossTests/PRDiffNativeViewTests.swift`
- `tools/boss/app-macos/README.md`
- `tools/boss/engine/feature-flags/src/flags/native_diff_viewer.rs`
- `lib/swift/diff-viewer/Sources/{DiffModel,DiffHighlighting,DiffViewer}/BUILD.bazel`

Estimated size: ~15 files / ~850 changed lines

Reasoning: Two surfaces already share one view, so the switch has a single insertion point. Delivers "Boss uses it for its diff views" on both existing surfaces with a runtime fallback.

Scope: in-scope

Effort: medium

Dependencies: Add benchmark mode and record the viewer against its performance targets, Show syntax highlighting in the diff view with an optional contents provider

### Supply full file contents to the diff viewer in Boss

Implement the library's contents provider over the engine's contents request so Boss diffs get full-file highlighting and files whose patch is too large or incomplete show a computed diff instead of a message, and verify the complete path on real pull requests.

Task kind: project_task

Major deliverables:

1. A Boss contents provider with correlated requests and cancellation when the pull request or snapshot changes. Files beyond the in-flight limit wait in a queue, nearest to the viewport first. A retryable rejection or timeout is retried with backoff while the file stays near the viewport; meanwhile, and if retries run out, the file uses hunk-only colour or keeps its message, never an error dialog. It requests only the old side of a modified or renamed file that has a patch, none for an added or deleted file that has one, and both sides for a file whose patch is too large or incomplete, whose header then says the diff was computed.
2. An in-flight limit and deadline set from measured contents requests: cold app and engine start, reconnect, cold open of a large pull request (mono#4984), a fast scroll through it and a file-list jump. The pull request states the observed peaks and chosen margins, shows that none of these cases trips a limit, and revisits the engine cache bound against the same traffic.
3. End-to-end verification against an isolated engine on real pull requests covering a rename, a deletion, a file whose patch GitHub omits for size and a base branch that has moved past the merge base, with captures and request counts in the pull request.

Likely changed files:

- `tools/boss/app-macos/Sources/PRFileContentsProvider.swift`
- `tools/boss/app-macos/Sources/Models+PRDiff.swift`
- `tools/boss/app-macos/Sources/PRDiffNativeView.swift`
- `tools/boss/app-macos/Sources/PRDiffDocumentAdapter.swift`
- `tools/boss/app-macos/Sources/EngineClient.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`
- `tools/boss/app-macos/Sources/ChatViewModel.swift`
- `tools/boss/app-macos/Sources/BossPRDiffCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/PRFileContentsProviderTests.swift`
- `tools/boss/engine/pr-diff/src/file_contents.rs`

Estimated size: ~11 files / ~900 changed lines

Reasoning: Mirrors the existing PR diff client; the traffic measurement and end-to-end verification are the substantive parts. Completes "syntax-highlighted" and "Boss uses it for its diff views" by connecting real pull request contents and verifying the complete path.

Scope: in-scope

Effort: medium

Dependencies: Serve full old and new file contents for pull request diffs from the engine, Use the new diff viewer in Boss behind a runtime switch

Non-blocking merge-order hints:

- Add benchmark mode and record the viewer against its performance targets / Show syntax highlighting in the diff view with an optional contents provider: Both edit the view's drawing code and the demo. Land the benchmark entry first; the highlighting entry forward-ports onto it and reruns the benchmark.
- Add unified and side-by-side row projections with changed-word ranges / Build diffs from two files or from a base file and a patch: Both add files to `DiffModel` and may run together. Either can land first; the other rebases.
