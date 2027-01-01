# Initial context from syntax

The default syntax policy uses a **12-line budget per complete piece**. It reuses
the full-file highlighting parse and keeps the range selector in `DiffModel`,
independent of Tree-sitter and drawing. Hosts opt in with `.syntax()`; Boss enables
it by default with a **Code context** checkbox to turn it off.

Long statements and declarations show up to three opening lines, plus their
attached comments or attributes, extending through the declaration's name when
needed, and keep the original patch around the change. The comment and attribute
part of an opening is bounded by the budget: the lines nearest the declaration
are kept and the rest sit behind a gap. Swift computed properties count as
declarations; stored properties do not. A comment that trails a statement is not
attached to the one after it. The omitted middle remains manually expandable. The budget decides whether a
piece is shown completely; it never caps or hides original patch lines. Context
is collected only under the syntax policy, so a host using the patch policy pays
for highlighting alone.

## Budget evidence

Collected on December 31, 2026 from the 400 ancestors of default-branch commit
`ce2b00e94ffdc7fcc28075e19d34716b7ff4941a`. The collector takes the newest modified
files for each language, at most three hunks per file, until it has eight hunks
each for Rust, Swift, Python and Starlark. Added/deleted files and files without
terminal newlines are excluded. This yielded **32 hunks in 18 file revisions**
from merged PRs #5871, #5868, #5867, #5847, #5846, #5802, #5793, #5788, #5780 and
#5734. This is a small recency sample, not a claim about every repository.

[Raw per-hunk measurements](syntax-context-corpus.csv) include the exact commit,
path and hunk index. The baseline is a unified patch with three context lines.
Added lines count newly revealed unchanged rows, once each, across both sides.
The existing patch contains 495 source rows across the selected hunks.

| Budget           | Added lines | Mean / hunk | Median / hunk | Complete containing pieces | Hunks with all found pieces complete |
| ---------------- | ----------: | ----------: | ------------: | -------------------------: | -----------------------------------: |
| Three-line patch |           0 |           0 |             0 |            15 / 46 (32.6%) |                               5 / 27 |
| 12               |          64 |        2.00 |           2.0 |            24 / 46 (52.2%) |                              11 / 27 |
| 20               |          64 |        2.00 |           2.0 |            24 / 46 (52.2%) |                              11 / 27 |
| 30               |         122 |        3.81 |           2.0 |            29 / 46 (63.0%) |                              14 / 27 |

A containing piece is the smallest registered syntax node that covers a
consecutive run of changed lines on one file side and also has code outside that
run, so a call or argument list that starts and ends within the changed lines does
not count. Old and new sides are measured separately. Five hunks have no such
piece, so they retain patch context and are excluded from the last column. Other
original hunks in the same file remain visible during evaluation. Windows from
either side reveal the corresponding unchanged rows on both sides, as they do in
the viewer.

| Language (8 hunks each) | Baseline rows | Added at 12 | Complete pieces, before → after |
| ----------------------- | ------------: | ----------: | ------------------------------: |
| Rust                    |           218 |          16 |                      2 → 8 / 11 |
| Swift                   |            83 |          20 |                      0 → 0 / 10 |
| Python                  |           120 |           4 |                    11 → 11 / 15 |
| Starlark                |            74 |          24 |                      2 → 5 / 10 |

Twelve and twenty are tied in this sample. Twelve is the smaller bound with that
coverage; thirty adds another 58 rows for five additional complete pieces, with
up to 24 added rows in one hunk. At twelve the increase is 64 / 495 =
**12.9%**, with at most seven added rows for any sampled hunk. None of the sampled
Swift pieces fits within twelve lines, so Swift gains openings rather than
complete pieces. Openings identify long enclosing pieces without making them
complete, which the completeness metric deliberately does not count.

Reproduce with `Demo/context_corpus.py --root <checkout> --revision
ce2b00e94ffdc7fcc28075e19d34716b7ff4941a --output <corpus.json>`, then
`bazel run //lib/swift/diff-viewer/Demo:diff_viewer_demo -- context <corpus.json>
--output <measurements.json>`.

## Display and fallback contract

The first draw of a file whose contents are already here (supplied with the
document or fetched, including when the parse is cached) waits up to 32 ms, two
frames, for its context. The wait happens once per file and never covers a
request to the host, so a file whose contents must be fetched draws its patch
first. A view does not move what has been drawn on its own: context that arrives
later for a drawn file is kept, and the file header offers **Show code context**,
which becomes **Hide extra context** once applied. This covers the files on the
first screen and those already shown when **Code context** is switched on.
Context for a file not yet drawn is applied directly. Changing the host policy
takes effect with a new document. The Boss checkbox prepares that new document
explicitly.

Missing contents, mismatched patch contents, unsupported languages, invalid UTF-8,
files over the existing 2 MiB limit, and parse errors around changed lines retain
the supplied patch. A parse error affects only the change that overlaps it; the
file's other changes still get context. Range union never removes patch rows. Existing verified-gap
machinery handles line numbers, copying, selection, manual expansion and reset.

The focused Bazel test suites cover every supported code language, structured
data and Markdown, attached comments/decorators, Unicode and CRLF, long conditions,
merging windows, fallback statuses, preserving patch rows in both layouts, reset,
a held parse released only after the visible file has actually drawn, and a first
draw that waits for local contents.

## Optimized viewer benchmark

Verdict: **slower** under the syntax policy — background coloring finishes 36.6
ms (+46.1%) unified and 34.9 ms (+41.7%) side by side later, because context is
collected then. Under the patch policy, which skips collection, there is no
clear change. First-frame times are too noisy to show a difference in either
policy.

[All 30 raw reports](syntax-context-benchmark.json) come from five fresh
processes per layout and variant, on an Apple M2 Max running macOS 27.3.1
(26C91), with `optimised: true`. Before is the viewer and demo built from
`46c384b012c64009a5649f9577b2ed1f00737de4`, the commit this change sits on; the
two after variants are one build of the change run with `--context patch` and
`--context syntax`. The variants were interleaved (before, after patch, after
syntax; unified then side by side), so they share the same load, which ranged
from 5.17 to 10.96. All use the same 34,209-byte, 18-file corpus patch and base
contents, a 1400×1000-point viewport at scale 2, highlighting and moves enabled,
and the existing scroll/jump script. Each process began with empty in-memory
highlight caches.

The values below are medians of five runs. Changes are relative to before.
Memory is the benchmark's added process footprint after scrolling and jumping.

| Layout       | Measurement          | Before | After, patch |  Change, patch | After, syntax |  Change, syntax |
| ------------ | -------------------- | -----: | -----------: | -------------: | ------------: | --------------: |
| Unified      | First frame, ms      |  13.79 |        12.22 | -1.57 (-11.4%) |          8.62 |  -5.17 (-37.5%) |
| Unified      | Contents colored, ms |  79.37 |        80.15 |  +0.78 (+1.0%) |        115.95 | +36.58 (+46.1%) |
| Unified      | Scroll p95, ms       |   1.24 |         1.31 |  +0.07 (+5.6%) |          1.27 |   +0.03 (+2.4%) |
| Unified      | Jump p95, ms         |   3.80 |         3.83 |  +0.03 (+0.8%) |          4.24 |  +0.44 (+11.6%) |
| Unified      | Added memory, MB     |  20.73 |        20.56 |  -0.17 (-0.8%) |         22.83 |  +2.10 (+10.1%) |
| Side by side | First frame, ms      |  15.07 |        17.93 | +2.86 (+19.0%) |          9.71 |  -5.36 (-35.6%) |
| Side by side | Contents colored, ms |  83.74 |        82.01 |  -1.73 (-2.1%) |        118.64 | +34.90 (+41.7%) |
| Side by side | Scroll p95, ms       |   1.48 |         1.56 |  +0.08 (+5.4%) |          1.70 |  +0.22 (+14.9%) |
| Side by side | Jump p95, ms         |   5.57 |         5.67 |  +0.10 (+1.8%) |          6.65 |  +1.08 (+19.4%) |
| Side by side | Added memory, MB     |  21.16 |        22.48 |  +1.32 (+6.2%) |         22.41 |   +1.25 (+5.9%) |

Generate the benchmark inputs with the collector's `--benchmark-dir <dir>`
option. Build each revision with `bazel build -c opt
--remote_download_outputs=toplevel //lib/swift/diff-viewer/Demo:diff_viewer_demo`,
keep a copy of each binary, and alternate `<binary> bench <dir>/benchmark.patch
--base-dir <dir>/base --output <report.json>`, adding `--mode side-by-side` for
that layout and `--context patch` or `--context syntax` for the new build. All 30
invocations exited with code 0. The held-parse test separately verifies that
first-frame display does not wait on parsing beyond the bounded time.

### Context walk cost

The table above measured a walk that visited every node through its own child
array and looked up each node's line range twice. It now uses one tree cursor,
reads each node's rows from the parser once and does not descend into leaves.

Verdict: **faster** under the syntax policy: background coloring finishes 29.5
ms (-25.5%) unified and 28.8 ms (-24.9%) side by side earlier. It is still 7.4
to 7.5 ms (+9 to 10%) later than under the patch policy in the same build.

Medians of five fresh processes per layout and variant, `-c opt`, on the same
Apple M2 Max (macOS 27.3.1), same corpus, viewport and script as above. Before is
commit `2d31bff3`; before and after were interleaved, with load from 9 to 23.

| Layout       | Contents colored, ms | Before | After |          Change |
| ------------ | -------------------- | -----: | ----: | --------------: |
| Unified      | Patch policy         |  78.89 | 78.59 |   -0.30 (-0.4%) |
| Unified      | Syntax policy        | 115.62 | 86.12 | -29.50 (-25.5%) |
| Side by side | Patch policy         |  78.97 | 79.31 |   +0.34 (+0.4%) |
| Side by side | Syntax policy        | 115.50 | 86.74 | -28.76 (-24.9%) |

Under the syntax policy the median first frame was 6.88 before and 7.00 ms after
unified, and 8.31 and 8.38 ms side by side.

## Visual evidence

The Boss component harness rendered the real `PRDiffContent` in a headless,
never-presented window, in both light and dark appearances. The target file was
prefetched below an introductory file, then scrolled into view after
preparation. This exercises the policy for a file not yet displayed. The
snapshot title and commit labels are fixture metadata, not a live PR.

The `engine-meta-first` states put `engine_meta.rs` first in the diff, where it is
drawn before the host returns its contents: the first shows the header's **Show
code context** control and `engine-meta-first-shown` shows the result of using it.

The other four states cover the flag-list addition from #5800 in `engine_meta.rs`, a
one-line match arm edit inside the long `prepare_device_recreate` function added
by #5871, a compact annotated Rust test, and the flag-list patch with missing
base contents. Images are registered by the harness with `--attach` and are not
checked into the repository.

The long-function state shows the function's opening, a 61-line expandable gap,
and then the opening of the enclosing `match`. The other states show the
flag-list's `matches!` condition and enclosing function, the complete test with
its comment and attribute, and the original patch context when base contents are
missing.
