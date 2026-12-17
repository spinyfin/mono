# DiffModel

A standalone, immutable Swift 6 model for unified diffs, with no Boss or UI dependency. Built with Bazel; the macOS test target supports macOS 14.

```swift
import DiffModel
import Foundation

let document = DiffDocument(patch: Data(patchText.utf8))
let perFile = DiffDocument(files: [
    DiffFileInput(oldPath: "file.swift", newPath: "file.swift", status: .modified,
                  source: .patch("@@ -1 +1 @@\n-old\n+new\n"))
])
```

Whole patches accept Git headers and plain `---`/`+++` unified file headers. Per-file inputs accept hunk text directly, including an empty patch for metadata-only entries. Rename, copy, added, deleted, mode-only and binary entries retain file metadata. Git C-quoted paths decode escaped UTF-8 bytes. LF and CRLF patch transport endings are accepted, judged from each file's first header line, so a CR in an LF patch stays part of the line; missing source newline markers are recorded on the preceding line.

The document stores one UTF-8 byte buffer. Line records reference content ranges, excluding the diff prefix and transport terminator; file ranges retain the exact input, including headers and newline markers. `text(in:)` decodes on demand. Per-file patch buffers are concatenated without inventing headers or delimiters.

File IDs use old/new paths; hunk IDs add both source ranges; line addresses use file, side and source line number. Context lines have two addresses. IDs remain equal when reparsing or switching presentation modes, and line addresses can name lines outside the visible hunks. Duplicate file path pairs in an input share an ID.

Invalid UTF-8, unsupported syntax, malformed or overlapping hunk ranges, and count mismatches produce a file error with no partial hunks. Raw bytes remain available and parsing resumes at the next file boundary. Unrecognised preambles become their own error section. An unavailable per-file input is not an error: it sets `DiffFile.unavailable`, with its message and whether the diff can be computed from both sides. Binary payloads remain raw rather than being decoded. Construct documents off the main thread for large inputs.

```sh
bazel test //lib/swift/diff-viewer/Tests/DiffModel:DiffModelTests
```

CI builds and tests `//lib/swift/...` on macOS and excludes it from Linux build, Clippy and test selections. Tests cover metadata, paths, byte ranges, error recovery and a generated 200,000-line patch; the large fixture is a correctness test, not a performance claim.
