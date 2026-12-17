# Diff Viewer Highlighting

The viewer highlights files with _full contents_ when verified, and falls back to **hunk-only** mode when contents are missing.

## Overview

Each line keeps `UTF-8` offsets and links back to the [specification](https://example.com/diff-viewer).

- Parse full sides when available
- Verify every context and changed line
- Drop multi-line captures in hunk-only mode

> Plain text is always preferable to inverted syntax colour.

## Rust example

```rust
// Fenced Rust code block spanning multiple lines.
pub fn greet(name: &str) -> String {
    let prefix = "hello";
    format!("{prefix}, {name}")
}
```

After the Rust fence, normal _emphasis_ and **strong** formatting resume on single lines.

## Python example

```python
# Fenced Python code block spanning multiple lines.
def compute_ratio(matched: int, total: int) -> float:
    if total == 0:
        return 1.0
    return matched / total
```

<!--
Multi-line HTML comment inside Markdown.
Contains *emphasis* and `code` that should not invert surrounding lines.
End of comment.
-->

## Closing notes

Use `DiffHighlighter` for automatic fallback while preserving side status values.

### Architecture summary

- `DiffModel` parses unified diffs and stores compact UTF-8 ranges.
- `DiffHighlighting` runs **tree-sitter** grammars off the main thread with a _64 MiB_ cache.
- `DiffViewer` renders rows with CoreText and paints arriving spans without moving scroll offsets.

### Verification checklist

1. Confirm every grammar ABI matches the linked runtime via `GrammarTests`.
2. Verify full-file highlighting with [WholeFileTests](https://example.com/whole-file) and `MarkdownTests`.
3. Check hunk-only colour agreement across every language fixture in `HunkAgreementTests`.
4. Ensure oversized files over `2 MiB` fall back cleanly to **line-local** highlighting.

> Missing colour is acceptable; inverted colour across hunk boundaries is not.

### Operational behaviour

When a host omits full contents or supplies a snapshot from an older commit, `DiffHighlighter` reports the exact `SyntaxSideStatus` while keeping single-line spans for safe hunks.

- Single-line _emphasis_, **strong**, and `code` spans remain highlighted.
- Multi-line fences and HTML comments stay plain whenever a delimiter is visible.
- Inline links such as [diff viewer guide](https://example.com/guide) keep link colour on single lines.
- Context lines use the **new** side while deleted lines use the **old** side.

### Caching and cancellation

Each completed file is keyed by its `SHA-256` digest and language name, so repeated views of the same commit share results across windows. Cancelling the last subscriber stops in-flight parsing immediately and never writes partial results into the cache.
