# Diff viewer

A native macOS diff viewer with no Boss dependency, built with Bazel for macOS 14. `DiffModel` reads diffs, `DiffViewer` draws them, `DiffHighlighting` colours them and `DiffCommenting` holds the types a host uses to offer conversations on the lines. `//lib/swift/diff-viewer:no_boss_deps_test` fails if the viewer or its demo comes to depend on anything under `tools/boss`.

## DiffViewer

`DiffView` (SwiftUI) and `DiffNSView` (AppKit) show a `DiffDocument` as a scrolling diff, unified or side by side.

```swift
import DiffModel
import DiffViewer
import SwiftUI

struct ChangesView: View {
    let document: DiffDocument
    @State private var target: DiffFileID?

    var body: some View {
        DiffView(document: document, scrollTarget: $target) { visible in
            // For example, select `visible` in a file list.
        }
    }
}
```

Set `scrollTarget` to bring a file to the top; the view sets it back to `nil`. In AppKit, assign `DiffNSView.document` and use `scroll(to:)`, `visibleFile`, `onVisibleFileChange`, `setCollapsed(_:file:)` and `isCollapsed(_:)`. `scroll(to:)` also accepts a `DiffLineAddress`, and expands a collapsed file if needed. Keep the document in state and build it off the main thread, because every new instance is laid out again. Collapsed files and the place in the top file carry over to files with the same paths.

`mode` is `.unified` (the default) or `.sideBySide`, set with `DiffView(document:mode:)` or `DiffNSView.mode` and switchable at any time. Side by side shows the old file on the left and the new one on the right, each with its own gutter. A change pairs its deletions and additions by position and fills the shorter side, and a context line appears in both columns. One row draws both columns, so they cannot scroll apart, and one horizontal offset moves both. Switching keeps the line at the top of the view and the collapsed files; switching straight back returns to exactly the same place. It clears the selection.

The view has a line-number gutter, change backgrounds, changed-word highlights, and file and hunk headers. The top file's header stays visible while it scrolls, and clicking a header collapses the file. Markdown files (`.md`, `.markdown`) wrap inside the column by default: continuation lines have no extra line number, the gutter number and `+`/`−` marker belong to the whole wrapped block, and in side-by-side view a row is as tall as the taller of its two sides so hunks stay aligned. Source files parsed with full file contents also wrap prose lines inside comments (including documentation comments) and multi-line strings: continuation lines line up with the start of the text after leading indentation and any comment marker, and copying returns the original line. Code lines, mixed lines (such as a statement with a trailing comment or a single-line string), interpolation lines, and strings holding SQL, JSON, tables, ASCII diagrams, or fenced code blocks stay on one line. With no file contents, a failed parse, or a file over the size limit, source lines do not wrap. When wrap information arrives after a file is shown, the line being read stays pinned at the same vertical position. Pass `wrapsLines: false` to `DiffView`, or set `DiffNSView.wrapsLines`, to turn wrapping off (demo captures and benchmarks take `--wrap off`). A file with nothing to draw, such as a binary file, a rename without changes or an unreadable diff, shows a one-line notice instead. `DiffTheme` has `.light`, `.dark` and `.system` (the default, which follows the appearance).

### Moved code

After the first frame is on screen, the view finds blocks of deleted lines that reappear as added lines, within a file and across the whole patch. Matching ignores leading spaces and tabs and compares the remaining UTF-8 bytes, so canonically equivalent spellings are not paired. Short or trivial blocks (braces, imports, blank lines) are ignored. A block moved with small edits inside stays one move; the edited lines stay ordinary changes. A line that repeats more than 32 times on either side is skipped, and more than 10,000 candidate runs yields the plain diff. Detection runs off the main thread, does not change row heights or scroll position, and gives up after 200 ms or five million comparisons, leaving the plain diff. Replacing the document cancels the previous match.

Moved lines use a quieter colour on both sides, distinct from added and removed in light and dark, keep their `+`/`−` signs, and draw a gutter marker on every moved line so colour is not the only distinction. The first line of each block is labelled "Moved to name:line" or "Moved from name:line", with ", re-indented" when only indentation changed. Clicking the label jumps to the other end and expands a collapsed destination. File headers keep the true added and removed counts and add the number of moved lines, for example `+580 −0, 527 moved`. An added file whose additions are at least half moved is labelled "Mostly moved from cost.rs" (or "cost.rs and history.rs" for several sources); clicking the label goes to the primary source. Moved code is not collapsed.

`showsMoves` (default true) turns the overlay off without reopening the diff. `onMovesChange` reports the overlay so a host can show the same counts in a file list. Copy still writes source text only.

Pass `showsMoves:` to `DiffView`, or set `DiffNSView.showsMoves`. Demo captures take `--moves off`.

### Selection, keys and VoiceOver

Drag to select source text across lines, hunks and files; a double click selects words, a triple click lines, and Shift-click extends. Dragging past an edge scrolls. Copy (`copy(_:)`, the Edit menu or Command-C) writes only source text, with no line numbers, change markers or headers, and includes the whole of a line that is drawn cut. Collapsed files contribute nothing. Side by side, a selection stays in the column where it began, even with the pointer over the other one, and copy takes that side only; filler rows contribute nothing. `selectedText` returns the same text. A new document clears the selection.

Clicking the text gives the view the keyboard; a host can also make it first responder.

| Keys                                                                   | Action                                                              |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------- |
| Arrows                                                                 | Scroll by a line, or sideways                                       |
| Space, Shift-Space, Page Up, Page Down                                 | Scroll by a page                                                    |
| Home, End, Command-Up, Command-Down                                    | Go to the start or end                                              |
| `]`, `[`                                                               | Next or previous file (`showNextFile`, `showPreviousFile`)          |
| `n`, `p`                                                               | Next or previous hunk (`showNextHunk`, `showPreviousHunk`)          |
| `=`, `+`                                                               | Reveal 20 more unchanged lines at the nearest gap                   |
| `*`                                                                    | Reveal the rest of the nearest gap                                  |
| `-`                                                                    | Restore the file's original hunks                                   |
| Shift with arrows, Home, End or Page keys; also with Option or Command | Extend the selection by character, line, word, line end or document |
| Command-A, Command-C                                                   | Select all, copy                                                    |
| `a`, Shift-A, Return, Escape                                           | With [annotations](#name-annotations): move, open, dismiss          |

The file and hunk commands and `copy` are Objective-C actions, so host menu items can send them up the responder chain. Without a selection, extending starts at the first line fully in view. Side by side, that is in the new column unless only the old one has a line there, and Command-A takes the selection's column, or else the new one.

Between hunks, and above the first and below the last hunk of a file, a row says how many unchanged lines are hidden. It offers 20 more from the hunk above, 20 more from the hunk below, or all of them; when 20 or fewer remain, only all. Opening a gap does not change added, removed or moved counts, and rebuilding that file keeps the line under the sticky header and the selection. A fully open gap joins the hunks on either side, with correct old and new line numbers; the file header's "Hide extra context" control, or `-`, restores the original hunks. The hidden lines come from the verified old side of the file, never guessed: while that side is loading the row says so, and if it is missing, too large or does not match the patch the control is omitted.

VoiceOver gets an element for each row in view. A source line reads its line number, whether it was added, removed, moved or unchanged, and its text; a deleted line uses its old number. A moved line also reads the partner file and line. Side by side, a row holding a deletion and an addition reads both. A file header reads the path, status, counts and state, and pressing it collapses or expands the file. Pressing a move label jumps to the other end. A hidden-context row reads how many lines remain and the offers, and pressing it shows all of them.

Only rows in the area being redrawn are laid out and drawn, and only lines near the viewport stay cached. Changed words and the widest line are computed off the main thread. A line is cut at 4,096 UTF-16 units.

### Name annotations

A host can mark names in the source text and hear what the user does with them, for example to show a card explaining a name. It is opt-in: with no annotations the view draws, scrolls and selects as before, tracks no pointer movement and does no work for them.

```swift
view.annotations = [DiffAnnotation(id: "parse", address: address, range: 4..<9)]
view.onAnnotationEvent = { event in
    switch event {
    case let .hoverEntered(target): // start a delay, then show a card by target.rect
    case let .hoverExited(target): // cancel the delay
    case let .activated(target, _): // show the card now, and keep it
    case .dismissed: // close whatever is open
    }
}
```

`DiffView` takes the same two as `annotations:` and `onAnnotationEvent:`, and delivers events a turn of the main actor after they happen.

An annotation has a `DiffLineAddress` (file, old or new side, line number), a text range and an identifier, which the viewer returns and never interprets. The range counts UTF-16 code units from the start of the line's text, decoded from UTF-8 and without the patch's `+`, `-` or space prefix or the line terminator, so `"a😀b"` has `b` at `3..<4`. A range that splits a surrogate pair, combining sequence or joined emoji is widened to whole characters. It is clipped to the part of the line that is drawn (lines are cut at 4,096 units); an empty result, or a line that is not shown (collapsed, or outside the diff), marks nothing. A context line has an address on each side: unified diffs show both, and side by side each shows in its own column.

A marked name gets a dotted line beneath it; syntax colours and changed-word backgrounds stay. `target.rect` is the visible part of the name in the coordinates of the `DiffNSView` or `DiffView`, with the origin at the top left and y growing downwards: what lies under a gutter, the other column or the sticky header is cut off. A wrapped name has one rectangle per visual line, and the event reports the one under the pointer, or else the first in view. A plain single click activates; dragging from a name selects text as usual, and double and triple clicks still select.

The host owns:

- What an identifier means, and everything it shows for it.
- Any hover delay, and whether a card stays after `hoverExited` (a pointer moving onto the host's own card ends the hover).
- Closing what it opened on `dismissed`. Its rectangle is stale: the view scrolled, or the document, mode, annotations or geometry changed, or the user pressed Escape. It is sent once, only after a target was reported, and may arrive while the view is laying out, so do not change the view in response. A hover that a dismissal ends gets no `hoverExited`.
- Replacing `annotations` along with `document`. They are matched by address alone and are not checked against the text.

With annotations set, `a` and Shift-A move to the next or previous marked name (`showNextAnnotation`, `showPreviousAnnotation`), scrolling to it and outlining it, Return activates it (`activateAnnotation`), and Escape dismisses. The actions are Objective-C, so hosts can also offer them in menus, which makes them discoverable. VoiceOver gets an "Open _name_" action on each row for each marked name in it.

### Picking lines and marks

A host can let a reader pick one line or a range, and can put marks in the gutter. Both are keyed by `DiffLineAddress`; a range is a `DiffLineRange` with two addresses on one side of one file. No row index is exposed. Picking and marks carry no meaning of their own; [commenting](#commenting) is built on them.

```swift
struct Review: View {
    let document: DiffDocument
    let marks: [DiffLineMark]
    @State private var picked: DiffLineRange?

    var body: some View {
        DiffView(document: document,
                 pickedRange: $picked,
                 onPickedLinesChange: { picked in
                     // file, side, first/last line, their exact text, and hunkID
                 },
                 marks: marks,
                 onMarkClick: { mark in
                     // The host decides what opening a mark means.
                 })
    }
}
```

Pass a `pickedRange` binding to enable picking. Pointing at a line shows a small add button in its gutter; clicking it picks that line. Drag the button along the gutter, or Shift-click another add button, to pick a range. Escape clears it. A range stays on the side and in the file where it began: an old-side range can include removed and unchanged lines, and a new-side range added and unchanged lines. In side-by-side view it stays in its column. Picked lines are highlighted. Text selection and copy work exactly as before.

`onPickedLinesChange` receives a `DiffPickedLines`: the `DiffLineRange`, the exact content of its first and last line, and the `DiffHunkID` of the first line's hunk. That is enough to find the same place after reparsing or a layout change. Setting the binding from the host sets or clears the same range. In AppKit, set `DiffNSView.linePickingEnabled`, `pickedRange`, `onPickedRangeChange` and `onPickedLinesChange`.

`DiffLineMark` has an `id`, a line address, a `symbol` drawn in the gutter, an accessibility label, and an optional count. Marks are drawn for every matching visible line and stay with their line through collapsing, unified/side-by-side switches and wrapping. Clicking one calls `onMarkClick` (or `DiffNSView.onMarkClick`). In AppKit, assign `DiffNSView.marks`.

With no `pickedRange` binding (or `linePickingEnabled == false`) and no marks, the viewer reserves no extra gutter and behaves exactly as before.

The keys add:

| Keys            | Action                                                                          |
| --------------- | ------------------------------------------------------------------------------- |
| `j`, `k`        | Move the current line cursor down or up (including within a non-scrolling diff) |
| `s`             | In side-by-side view, switch the current line cursor between old and new sides  |
| `x`             | Pick the current line on its own side                                           |
| `X` (Shift-`x`) | Extend the picked range to the current line on the range's side                 |
| `m`, `M`        | Go to the next or previous mark, wrapping at the ends                           |
| Escape          | Clear the picked range (forwarded to the host when nothing is picked)           |

The current line cursor is outlined in its side's line-number gutter and announced to VoiceOver; after it scrolls out of view, picking uses the first visible line. Tab retains ordinary focus navigation.

VoiceOver reads a row's marks after its line, and a source row offers pick and extend custom actions. A row with marks also offers an action per mark.

### Inline content

A host can put its own content between lines, for example a conversation or a reply field. The viewer places and sizes the content; it never interprets it.

```swift
let address = DiffLineAddress(file: file, side: .new, lineNumber: 42)
let content = DiffInlineContent(id: "thread-1", address: address) {
    ConversationView(thread: thread)
}
DiffView(document: document, inlineContent: [content])
```

`DiffInlineContent` takes a stable `id`, a `DiffLineAddress`, and a SwiftUI view. It also takes a `DiffLineRange`, in which case the content goes below the range's last line. AppKit hosts can pass an `NSView` with `init(id:address:appKitView:)` or the range equivalent. `DiffView` takes `inlineContent:`; `DiffNSView` exposes the same as `inlineContent`.

- Content appears directly below its line, in host order when several items share a line. A range uses its last line. No row index is exposed.
- The viewer measures the content at the width of its column. Height follows the content as it changes, including typing and streaming answers. Only that file's heights are rebuilt, and the line at the top of the view stays at the same position. When the content itself is at the top, its own top stays put.
- Content hosted by id is kept, so scrolling, unified/side-by-side switches, expansion and replacement documents preserve its focus, text, cursor and selection. Content that has not been reached yet is created lazily; once created it stays available even far off screen.
- Side by side, content sits under its side and the row takes the taller side. Content is measured at its column width, not by its unconstrained ideal width: AppKit content that still needs more than that column makes the whole row span both columns, so it never overlaps the other side, while wrapping text stays under its side.
- While hosted content has focus, keys go to it. Escape returns focus to the diff. VoiceOver reads the content immediately after its line. Selecting and copying code skips it.
- Collapsing a file hides its content; the file header shows a small bubble when it has any. `DiffLayout.hasInlineContent(file:)` and the spoken header expose the same state.
- A new document keeps content whose line still exists. `onInlineContentMissing` reports the identifiers whose line is known to be gone; their content is hidden, never moved to a guessed line. Remove those identifiers from `inlineContent` to release their views. A line outside the patch's hunks is unknown until its file's contents have arrived: while the viewer has no contents for that file, the item stays unknown and is not reported missing. Once contents arrive, the item is reported only if they show the line is absent.

With no inline content, no rows are inserted and layout, drawing and memory are unchanged.

The demo can show an example conversation:

```sh
bazel run //lib/swift/diff-viewer/Demo:diff_viewer_demo -- \
    capture changes.patch --inline-content a.swift:new:42 --output inline.png
# Unified and side by side, light and dark.
for mode in unified side-by-side; do
  for appearance in light dark; do
    bazel run //lib/swift/diff-viewer/Demo:diff_viewer_demo -- \
        capture changes.patch --inline-content a.swift:new:42 \
        --mode "$mode" --appearance "$appearance" --output "inline-$mode-$appearance.png"
  done
done
```

`bench` takes `--inline-count <n>` to insert that many example conversations spread over the patch, and records the count in its JSON report.

### Commenting

A host can offer conversations on the lines of a diff by giving the viewer a commenting backend. The viewer draws the writing box, the conversations, their gutter marks and the keys; the host decides what can be written, what it means and where it is kept. Without a backend nothing appears and the viewer behaves and performs as before.

The value types and protocols are in `DiffCommenting`, which depends only on `DiffModel` and Foundation, so a backend can be written and tested without the views. `DiffViewer` does not re-export it: `import DiffCommenting`.

```swift
import DiffCommenting
import DiffModel
import DiffViewer
import SwiftUI

@MainActor
final class Notes: DiffCommentBackend {
    private var list: [DiffConversation] = []
    private var listeners: [UUID: AsyncStream<[DiffConversation]>.Continuation] = [:]

    func actions(for place: DiffCommentPlace) -> [DiffCommentAction] {
        var actions = [DiffCommentAction(id: "note", title: "Note", symbol: "note.text",
                                         placeholder: "Write a note")]
        if place.range.side == .new {
            actions.append(DiffCommentAction(id: "suggest", title: "Suggest", symbol: "pencil.line",
                                             placeholder: "Why this is better",
                                             collects: .messageAndEditedLines))
        }
        return actions
    }

    func conversations() -> AsyncStream<[DiffConversation]> {
        AsyncStream { continuation in
            let id = UUID()
            listeners[id] = continuation
            continuation.yield(list)
            continuation.onTermination = { [weak self] _ in
                Task { @MainActor in self?.listeners[id] = nil }
            }
        }
    }

    func submit(_ submission: DiffCommentSubmission) async throws {
        let message = DiffCommentMessage(id: UUID().uuidString, author: "You", date: .now,
                                         markdown: submission.message,
                                         editedLines: submission.editedLines)
        list.append(DiffConversation(id: UUID().uuidString, place: submission.place, messages: [message]))
        listeners.values.forEach { $0.yield(list) }
    }

    func reply(_ text: String, to conversation: DiffConversation.ID) async throws {
        // Add a message and yield the list again.
    }
}

struct Review: View {
    let document: DiffDocument
    let notes: Notes

    var body: some View {
        DiffView(document: document, commenting: notes)
    }
}
```

In AppKit, assign `DiffNSView.commenting`. Commenting turns line picking on by itself; a `pickedRange` binding is still honoured.

**Actions.** `actions(for:)` is asked for each picked place and returns the `DiffCommentAction`s offered there: an `id`, a `title`, an SF Symbol name, placeholder text, and what it `collects`. `.message` collects text. `.messageAndEditedLines` also gives the reader a copy of the picked lines to edit and shows the difference as a small diff. The viewer attaches no meaning to an action: it shows the titles and hands the chosen one back in the `DiffCommentSubmission`. Return one, two or more, vary them by file, side or line, or return none to offer no writing box there.

**Conversations.** A `DiffConversation` has an `id`, a `DiffCommentPlace` (a `DiffLineRange` and the exact text of those lines when it was written), its `DiffCommentMessage`s (`author`, `date`, `markdown`, and `editedLines` for a message that proposes replacement lines), an optional `DiffConversationState` and `isResolved`. The state is a `label`, a `symbol` and a `tone` (`neutral`, `accent`, `positive`, `caution`, `critical`) that the host chooses; the viewer shows it as a badge and never decides it. A resolved conversation starts collapsed.

**The backend.** `DiffCommentBackend` is main-actor bound. `conversations()` returns a stream of the whole current list: yield it once on subscription and again after every change. For text that arrives gradually, yield the list again as the message's `markdown` grows, with `isStreaming` set until it is complete. `submit(_:)` and `reply(_:to:)` are `async throws`: while one runs the box shows "Sending…", and if it throws, the text is kept, the error's description is shown under it and the button becomes "Retry". The viewer adds nothing to the list itself; a submitted message appears when the backend publishes it.

Editing, deleting and resolving are optional. `operations(for:message:)` returns the `DiffCommentOperations` (`.edit`, `.delete`, `.resolve`) the backend supports for a message, or for the conversation when `message` is `nil`, so a host can allow editing only the reader's own messages. Controls for operations not returned are not shown. The default returns none, and the default `edit`, `delete` and `setResolved` throw `DiffCommentError.unsupported`.

**Drafts.** Unsent text is saved on every change through a `DiffCommentDraftStore` (`drafts()`, `save(_:)`, `removeDraft(for:)`), keyed by what it is for: a place, a reply to a conversation, or an edit of a message. The default, `DiffCommentMemoryDrafts`, lasts as long as the view. Pass `commentDrafts:` to `DiffView`, or set `DiffNSView.commentDrafts`, to keep them across launches. Picking somewhere else leaves a ✎ mark on the lines with a draft; picking them again brings the text back. A draft whose lines are no longer in the document is listed with that file's missing conversations, with its original lines and its text, so it can still be sent or discarded; once listed, its box stays while emptied, until it is cancelled or sent. A draft is removed when it is sent or cancelled.

**Missing places.** A conversation is shown under the last line of its place when those lines are in the diff with the same text. When they are not, it goes in a list at the end of that file, with its original lines, and can still be read and replied to. The viewer never guesses a new place. A host that knows where the lines went publishes the conversation again with a new `place`.

A place outside the hunks is compared with the file's contents. Until a `DiffContentProvider` has supplied them, the place is unknown and the conversation waits; it appears once the hidden context around it is expanded. When the contents cannot be had (no provider, or the fetch failed), the conversation is listed as missing, so none is silently dropped. This differs from [inline content](#inline-content), which stays unknown in that case. Conversations for a file that is not in the document are not shown. A file with no lines to draw, such as a binary file, still lists its missing conversations and unsent drafts below the unavailable-content row, with their original text.

**Drawing messages.** Message text is drawn as Markdown. Pass `commentMessage:` to `DiffView`, or set `DiffNSView.commentMessageContent`, to draw the body of a message yourself; the viewer still draws the author, time and controls. Colours and fonts come from the viewer's `DiffTheme`, which gains `commentAccent` and `commentCaution`.

**Marks and ids.** Each placed conversation has a gutter mark with its message count (● open, ✓ resolved); clicking it collapses or reopens the conversation. The viewer's own marks and inline items use ids beginning `diff-comment/`; a host's `marks` and `inlineContent` are kept beside them and must not use that prefix.

The keys add:

| Keys     | Action                                                                                                                                                             |
| -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `c`      | Write on the picked lines, picking the current line if nothing is picked                                                                                           |
| `t`, `T` | Go to the next or previous conversation, including missing ones, wrapping at the ends. With no current one and none on screen, go onwards from the scroll position |
| `o`      | Collapse or reopen the current conversation                                                                                                                        |
| `r`      | Reply to the current conversation                                                                                                                                  |
| ⌘Return  | In a writing box, send                                                                                                                                             |
| ⌘1 … ⌘9  | In a writing box, choose that action                                                                                                                               |
| Escape   | In a writing box, return to the diff; again, clear the pick (the draft is kept)                                                                                    |

VoiceOver reads a conversation's mark after its line ("Conversation, 2 messages", then the state), a writing box as "Write on" and its lines, each line of an edited copy as unchanged, removed or added, and a send that failed as "Not sent" with the error.

The demo has a commenting example with an in-memory backend and three actions, "Note", "Suggest" (which collects edited lines, on the new side only) and "Flag". It shows its own patch, so it needs only `--output`:

```sh
bazel run //lib/swift/diff-viewer/Demo:diff_viewer_demo -- \
    capture --comments conversation --output conversation.png
```

`--comments` takes `compose`, `suggest`, `sending`, `failed`, `draft`, `conversation`, `streaming`, `reply`, `collapsed` or `missing`, with `--mode`, `--appearance`, `--size` and `--scale` as usual.

### Initial code context

Hosts can opt into `DiffView(contextPolicy: .syntax())` or set
`DiffNSView.contextPolicy = .syntax()` before assigning a document. The default
is `.patch`, which keeps the supplied hunk context. The syntax budget defaults to
12 lines per complete piece. Boss enables code context
by default and exposes a **Code context** checkbox above the diff.

Whole-file highlighting extracts a compact syntax index from the same Tree-sitter
parse used for colour. `SyntaxContext.ranges(changed:lineBudget:)` selects additional
line ranges without depending on drawing or diff types. It includes the smallest
complete statement, condition, list or declaration that fits the budget, and the
enclosing function or type. Longer pieces contribute their opening, with an
expandable gap before the changed lines. Attached comments and attributes stay
with their declaration. Touching ranges merge; original hunk lines are retained.

Context is applied only before a file's first draw. Parsing never delays the
first frame, and a late result leaves a displayed file in place, including after
scrolling away and back. Prefetched files can receive context before they appear.
Missing, oversized, mismatched or locally unparseable contents keep patch context.
Manual expansion, copying, counts, line numbers and **Hide extra context** use the
same verified file contents as ordinary expansion.

The [context evaluation](docs/syntax-context.md) records the budget comparison,
recent merged-hunk corpus and optimised viewer benchmark.

### Syntax highlighting and file contents

The view colours nothing until it is given a highlighter. `DiffViewer` does not depend on `DiffHighlighting`, so the host passes one in, and can also pass a `DiffContentProvider` for the files behind the diff.

```swift
import DiffHighlighting
import DiffModel
import DiffViewer
import Foundation

let highlighter = DiffHighlighter()  // Keep one, so that its cache is shared.

struct Checkout: DiffContentProvider {
    let base: URL
    let head: URL

    func contents(for file: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
        let old = try file.oldPath.map { try Data(contentsOf: base.appending(path: $0)) }
        var new: Data?
        if sides == .both, let path = file.newPath { new = try Data(contentsOf: head.appending(path: path)) }
        return DiffFileContents(old: old, new: new)
    }
}

DiffView(document: document, highlighter: highlighter, contents: Checkout(base: base, head: head))
```

In AppKit, pass both to `DiffNSView(highlighter:contents:)` or set `highlighter` and `contents` before `document`; a later change applies to the next document. The language comes from the file's extension. `DiffTheme.syntax` holds the colours.

Text is drawn plain at once. Colour and prose wrap offsets arrive together: wrapping can make rows taller, and the scroll offset adjusts to keep the line being read at the same vertical position. Work is done for files within a viewport of the visible area, those in view first, and is cancelled when the document changes.

| File in the document                   | What the provider is asked for | What is shown                                                                                          |
| -------------------------------------- | ------------------------------ | ------------------------------------------------------------------------------------------------------ |
| Patch                                  | The old side                   | Hunk-only colour, then whole-file colour once the base has been verified; hidden context can be opened |
| `.unavailable` with `canCompute`       | Both sides                     | The message, then the computed diff, marked "Computed from file contents"                              |
| Both sides already held by `DiffModel` | Nothing                        | Whole-file colour; hidden context can be opened                                                        |

The new side of a patched file is derived from the base and the patch, never taken from the provider. The old side is asked for every expandable text file, including languages the highlighter does not cover and when no highlighter is set, so hidden context can be named. A provider that throws or returns no base leaves hunk-only colour, or the message, and no expand control. A base that does not match the patch does the same, and the file header says "File contents do not match the patch". A computed diff needs every side the file has, and keeps the line at the top of the view where it was. The view asks for each file at most once per document and does not limit requests in flight; queueing and retries belong to the provider.

```sh
bazel test //lib/swift/diff-viewer/...
```

### Demo

`diff_viewer_demo` renders a diff, with syntax colour, to PNG, or benchmarks the viewer on a patch, from a window that is never presented.

```sh
# A patch, coloured from its hunks alone.
bazel run //lib/swift/diff-viewer/Demo:diff_viewer_demo -- \
    capture changes.patch --output changes.png --appearance dark
# Whole-file colour, from one base file for a one-file patch,
# or from a directory holding base files at their old paths.
bazel run //lib/swift/diff-viewer/Demo:diff_viewer_demo -- \
    capture one.patch --base old.swift --output one.png
bazel run //lib/swift/diff-viewer/Demo:diff_viewer_demo -- \
    capture changes.patch --base-dir base/ --output changes.png
# Two files, whose diff is computed.
bazel run //lib/swift/diff-viewer/Demo:diff_viewer_demo -- \
    capture old.swift new.swift --output diff.png
```

Relative paths are resolved against the directory `bazel run` was called from. `--size 1200x800` and `--scale 2` set the image size, `--mode side-by-side` picks the layout, `--collapse <path>` collapses a file, `--scroll-to <path>` brings a file to the top, and `--scroll-by <x>,<y>` then scrolls by that many points. `--select <x>,<y>,<x>,<y>` selects between two points of the view, measured from its top left. `--pick <path>:<side>:<line>[-<last>]` picks a line or range, `--hover <path>:<side>:<line>` shows the add button, and `--mark <path>:<side>:<line>:<symbol>[:<count>]` adds a gutter mark (repeatable); `--inline-content <path>:<side>:<line>[-<last>]` inserts the example conversation below a line or range (repeatable); `side` is `old` or `new`. `--moves off` keeps ordinary added and removed colours. `--expand step` or `--expand all` opens hidden context after the view settles (`closed` is the default). Scroll bars are left out, so the result does not depend on the machine's scroll bar setting.

`time` prints how long the diff of two files takes to compute. The target is 25 ms off the main thread for two 3,000-line files with one line in ten changed; measure an optimised build.

```sh
bazel run -c opt --remote_download_outputs=toplevel //lib/swift/diff-viewer/Demo:diff_viewer_demo -- \
    time old.swift new.swift --runs 50
```

On an Apple M2 Max, 50 runs of that case took a median of 2.4 ms.

`bench` opens a patch, runs a scripted scroll and a jump to every file, and writes timings, row counts and memory as JSON to standard output or `--output`. Measure an optimised build:

```sh
bazel run -c opt --remote_download_outputs=toplevel //lib/swift/diff-viewer/Demo:diff_viewer_demo -- bench changes.patch
```

It takes `--mode`, `--size` (default 1400x1000), `--scale` and `--appearance`, colours source text unless given `--highlight off`, and takes `--base` or `--base-dir` as `capture` does, which adds the time from the contents arriving to the visible rows coloured. [Performance](docs/performance.md) records the results against the design's targets and explains how to read them.

## DiffModel

A standalone, immutable Swift 6 model for unified diffs, with no Boss or UI dependency. Built with Bazel; the macOS test target supports macOS 14.

```swift
import DiffModel
import Foundation

let document = DiffDocument(patch: Data(patchText.utf8))
let perFile = DiffDocument(files: [
    DiffFileInput(oldPath: "a.swift", newPath: "a.swift", status: .modified,
                  source: .patch("@@ -1 +1 @@\n-old\n+new\n")),
    DiffFileInput(oldPath: "b.swift", newPath: "b.swift", status: .modified,
                  source: .patchWithBase("@@ -1 +1 @@\n-old\n+new\n", base: Data("old\n".utf8))),
    DiffFileInput(oldPath: "c.swift", newPath: "c.swift", status: .modified,
                  source: .contents(old: Data("old\n".utf8), new: Data("new\n".utf8))),
])
let fullNew = perFile.fullText(for: perFile.files[1], side: .new)
```

Whole patches accept Git headers and plain `---`/`+++` unified file headers. Per-file inputs accept a `DiffFileSource` per file: `.patch` for hunks directly (including an empty patch for metadata-only entries), `.patchWithBase` for hunks plus the full base file, `.contents` to compute a diff from two files (`nil` marks an absent side), or `.unavailable` for a message with whether the diff can be computed from both sides. Rename, copy, added, deleted, mode-only and binary entries retain file metadata. Git C-quoted paths decode escaped UTF-8 bytes. LF and CRLF patch transport endings are accepted, judged from each file's first header line, so a CR in an LF patch stays part of the line; missing source newline markers are recorded on the preceding line.

**Base file and patch.** For `.patchWithBase` (and `DiffDocument.applyPatch(of:toBase:)`), every context and deleted line is verified against the base at its line number, including final-newline presence and hunk alignment, before deriving the full new file. If any check fails or the base is not UTF-8 text, `DiffFile.baseRejection` records the reason, full contents are omitted, and the parsed hunks stay intact as if the patch arrived alone. Complete patches for added and deleted files already contain the whole file, so `fullContent(for:side:)` and `fullText(for:side:)` derive their present side without a base.

**Two files.** `.contents(old:new:)` compares lines by exact bytes, trims common prefix and suffix, splits on lines that occur once on each side (via longest increasing subsequence), compares each remaining gap with `difference(from:)`, and groups edits into hunks with three lines of context and the same line records as the parser (`DiffFile.isComputed == true`). Any gap with more than 4,000 lines across both sides is emitted as a full replacement to bound cost. Non-UTF-8 or NUL-containing inputs set `isBinary = true` and `unavailable` (`canCompute: false`) instead of computing a diff.

The document stores one UTF-8 byte buffer. Line records reference content ranges, excluding the diff prefix and transport terminator; file `rawByteRange` retains raw patch input, including headers and newline markers. `text(in:)` decodes on demand; `fullContent(for:side:)` and `fullText(for:side:)` return verified complete file contents for each side when available. Per-file patch buffers are concatenated without inventing headers or delimiters.

File IDs use old/new paths; hunk IDs add both source ranges; line addresses use file, side and source line number. Context lines have two addresses. IDs remain equal when reparsing or switching presentation modes, and line addresses can name lines outside the visible hunks. Duplicate file path pairs in an input share an ID.

### Layout

The row types, height index and changed words are `package` declarations, shared by the library's modules and hidden from hosts, so no public API exposes a row index. A module or test that uses them sets `package_name = "diff_viewer"`.

`DiffRowProjection` lays a document out as unified or side-by-side rows that refer to the same line records, and finds the row of any line address the diff shows. A change lists its deletions then its additions in unified mode, and pairs them by position side by side. `DiffHeightIndex` gives exact row offsets and finds the row at a point; replacing one file's rows recomputes that file and the file table only. `DiffDocument.changedWords(file:hunk:)` returns the changed words of paired lines, skipping lines over 1,000 characters and pairs where fewer than 40% of the non-whitespace characters match.

### Errors and tests

Invalid UTF-8 patches, unsupported syntax, malformed or overlapping hunk ranges, and count mismatches produce a file error with no partial hunks. Raw bytes remain available and parsing resumes at the next file boundary. Unrecognised preambles become their own error section. An unavailable per-file input is not an error: it sets `DiffFile.unavailable`, with its message and whether the diff can be computed from both sides. Binary payloads remain raw rather than being decoded. Construct documents off the main thread for large inputs.

```sh
bazel test //lib/swift/diff-viewer/Tests/DiffModel:DiffModelTests
```

CI builds and tests `//lib/swift/...` on macOS and excludes it from Linux build, Clippy and test selections. Tests cover metadata, paths, byte ranges, error recovery, a generated 200,000-line patch, computed line-diff round-trips across generated and real file pairs, missing final newlines, CRLF, empty/absent/non-text sides, base verification/rejection, and the 4,000-line gap limit; large fixtures are correctness tests, not a performance claim.

## Full-file highlighting

`DiffHighlighting.FullFileHighlighter` implements the model's `SyntaxHighlighting` protocol. Keep one instance to share its cache across documents. It accepts UTF-8 contents and a language name (`rust`, `swift`, `typescript`, `tsx`, `python`, `yaml`, `markdown`, `starlark`, or `proto`, including common fence aliases).

```swift
import DiffHighlighting

let highlighter = FullFileHighlighter()
let colors = try await highlighter.highlights(
    document: document, file: document.files[0].id,
    oldContents: oldData, newContents: newData, language: "swift"
)
```

Every context and deleted line must match the old contents, and every context and added line must match the new contents, including line numbers and final-newline markers. Comparison uses exact bytes, treating CRLF and LF terminators as equivalent. One mismatch rejects the entire side; `oldStatus` and `newStatus` explain rejection, missing input, invalid UTF-8, unsupported languages and the 2 MiB per-side limit. Rejected sides produce no spans. Deleted lines use old-side addresses; added and context lines use new-side addresses.

The parser and query cache belong to a background actor. Whole-file state includes comments and strings opened outside the hunks. Markdown runs block and inline queries and highlights supported fenced languages one level deep. Unknown fences stay plain. `SyntaxSpan` stores line-relative UTF-8 offsets and a semantic color for the host's theme. `highlight(contents:language:)` also exposes compact whole-file results without a patch, including per-line `wrapOffsets` computed by `ProseWrapping` from a per-language Tree-sitter node-kind table (`line_comment`/`block_comment`/`comment`/`multiline_comment`, multi-line strings, and interpolation nodes).

### Prose wrapping heuristic

`ProseWrapping` wraps a line only when all of it (apart from leading indentation and any comment marker) lies inside a comment or multi-line string without parse errors or interpolation expressions, and the text reads as prose:

- Fenced code blocks (` ``` ` / `~~~`) inside comments or multi-line strings are tracked across lines and never wrap.
- Opening and closing quote lines wrap when only indentation and the delimiter surround the prose (`"""Long summary…` / `…end."""`). Assignment openers such as `query = """…` stay on one line.
- Multi-line strings that look like structured data (a SQL statement opening in any case, two or more lines starting with an uppercase SQL or clause keyword such as `FROM` or `AND`, two or more lower- or mixed-case keyword lines that together form a statement, two or more JSON key-value lines, or outer `{...}` / `[...]` / `<...>` delimiters) or like a shell script (a shebang, `set -` / `set +` options, `$` parameter expansions other than a bare amount such as `$5`, `if [` / `if [[`, a recognized command such as `echo` / `mkdir` / `bazel`, or an ambiguous English-word command such as `make` / `source` / `declare` followed by shell shape such as a flag, quote, path, or variable; `${…}` on a row holding a native template substitution is not shell evidence) are skipped as a whole. Detection includes the opening delimiter row's payload and the last row's payload before any real closing delimiter; a YAML block scalar has no closing delimiter, so its final content line is inspected as content.
- Individual lines are rejected if they start with table/box/fence markers (`|`, `{`, `}`, ` ``` `, `~~~`, `+-`, `+=`, `---`, `===`, `***`), end with `;` or `{`, contain two or more `|` characters, contain box-drawing characters (U+2500–U+257F) or runs of 3+ interior spaces (aligned columns), contain heavy code punctuation (`&&`, `||`, `===`, `!==`, or >10% code symbols), or fail the word check (at least 4 non-marker tokens and 4 word-like tokens, >=65% word-like tokens, and >=65% letters + spaces). Inline backticked identifiers (including prose starting with `` `name` ``) remain word-like.

Known conservative false negatives and false positives observed on this repository:

- Prose lines that list alternatives with inline `|` inside backticks (e.g. `` `codex | claude | grok | ...` ``) are skipped because of the two-pipe table guard.
- Long shell/CLI command comments with few code symbols (e.g. `log stream --predicate 'subsystem == "..." AND ...'`) can still pass the word-ratio test and wrap.
- Custom CLI invocations in multi-line strings that do not use `$`, a shebang, `set`, or a recognized command prefix (e.g. `releaser publish the production bundle for every remaining target`) can still wrap those lines.
- Documentation strings whose prose begins a line with an unambiguous shell command (`echo`, `git`, `bazel`, …) stay unwrapped. Ambiguous English-word commands (`make`, `source`, `declare`, `local`, `wait`, `head`, `sort`, `cut`, `node`, `touch`, `exit`, `cat`, …) only suppress wrapping when followed by shell shape (a flag, quote, path, variable, or assignment), so ordinary prose lines beginning with those words still wrap.

Completed results use a 64 MiB LRU by default, keyed by SHA-256 of the exact contents and language. The byte accounting includes allocated span and line-index arrays plus entry bookkeeping; the cache retains no source text or parse trees. The initializer accepts a smaller fixed limit for hosts with a tighter memory allowance. Concurrent requests for the same key share a parse. Cancellation immediately detaches a subscriber and cancels shared parsing when its last subscriber leaves; cancelled or failed results never enter the cache.

## Hunk-only highlighting

`DiffHighlighting.HunkHighlighter` provides the cautious path used when full file contents are missing, oversized, invalid UTF-8, or rejected by patch verification. `DiffHighlighting.DiffHighlighter` implements `SyntaxHighlighting` by combining `FullFileHighlighter` (sharing its compiled query cache and LRU) with per-side `HunkHighlighter` fallback while preserving `oldStatus` and `newStatus` so callers can still observe rejections.

Hunk-only highlighting enforces the line-local rules:

1. Each side of each hunk is parsed alone, and captures that span a line break are dropped.
2. Any hunk containing a multi-line delimiter for its language (`"""` / `'''` for Python and Starlark, `"""` for Swift, `/*` / `*/` for Rust, Swift, TypeScript, TSX, and Protocol Buffers, backticks for TypeScript and TSX, raw-string delimiters for Rust, fences and HTML comments for Markdown, and block scalar headers or unbalanced quotes for YAML) is left plain.
3. Any Rust hunk containing a line with an unbalanced `"` is left plain.
4. Text inside parse-error regions is left plain, and a hunk whose error regions cover more than 20% of its non-whitespace bytes is left completely plain.

A hunk that starts or ends inside a block can parse badly on its own, so a failing parse is retried between synthetic lines and kept only if it has fewer errors: a `<>` fragment for TSX, and for Protocol Buffers an enclosing `message`, `service`, or `enum` block, since fields, rpcs and enum values are only valid inside one.

```sh
bazel test //lib/swift/diff-viewer/Tests/DiffHighlighting:DiffHighlightingTests
```
