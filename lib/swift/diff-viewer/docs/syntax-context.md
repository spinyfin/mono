# Initial context from syntax

The default syntax policy uses a **12-line budget per complete piece**. It reuses
the full-file highlighting parse and keeps the range selector in `DiffModel`,
independent of Tree-sitter and drawing. Hosts opt in with `.syntax()`; Boss enables
it by default with a **Code context** checkbox to turn it off.

Long statements and declarations show up to three opening lines, plus their
attached comments or attributes, extending through the declaration's name when
needed, and keep the original patch around the change.
The omitted middle remains manually expandable. The budget decides whether a
piece is shown completely; it never caps or hides original patch lines.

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
| Three-line patch |           0 |           0 |             0 |            31 / 48 (64.6%) |                              15 / 29 |
| 12               |          52 |        1.63 |           1.5 |            34 / 48 (70.8%) |                              18 / 29 |
| 20               |          52 |        1.63 |           1.5 |            34 / 48 (70.8%) |                              18 / 29 |
| 30               |         112 |        3.50 |           2.0 |            37 / 48 (77.1%) |                              20 / 29 |

A containing piece is the smallest registered syntax node covering a consecutive
run of changed lines on one file side. Old and new sides are measured separately.
Three hunks have no such piece, so they retain patch context and are excluded from
the last column. Other original hunks in the same file remain visible during
evaluation. Windows from either side reveal the corresponding unchanged rows on
both sides, as they do in the viewer.

| Language (8 hunks each) | Baseline rows | Added at 12 | Complete pieces, before → after |
| ----------------------- | ------------: | ----------: | ------------------------------: |
| Rust                    |           218 |           7 |                      8 → 8 / 11 |
| Swift                   |            83 |          17 |                      7 → 7 / 10 |
| Python                  |           120 |           4 |                    12 → 12 / 16 |
| Starlark                |            74 |          24 |                      4 → 7 / 11 |

Twelve and twenty are tied in this sample. Twelve is the smaller bound with that
coverage; thirty adds another 60 rows for three additional complete pieces.
At twelve the increase is 52 / 495 = **10.5%**, with at most seven added rows for
any sampled hunk. Openings can still identify long enclosing functions without
making those functions complete, which the completeness metric deliberately
does not count as a complete piece.

Reproduce with `Demo/context_corpus.py --root <checkout> --revision
ce2b00e94ffdc7fcc28075e19d34716b7ff4941a --output <corpus.json>`, then
`bazel run //lib/swift/diff-viewer/Demo:diff_viewer_demo -- context <corpus.json>
--output <measurements.json>`.

## Display and fallback contract

The first frame never waits for parsing. Context can be applied before the first
draw of a file, including files prepared through viewport prefetching. Once any
part of a file has been drawn in the viewport, late parsing does not expand it,
even after the reader scrolls away. Changing the host policy takes effect with a
new document. The Boss checkbox prepares that new document explicitly.

Missing contents, mismatched patch contents, unsupported languages, invalid UTF-8,
files over the existing 2 MiB limit, and parse errors around changed lines retain
the supplied patch. Range union never removes patch rows. Existing verified-gap
machinery handles line numbers, copying, selection, manual expansion and reset.

The focused Bazel test suites cover every supported code language, structured
data and Markdown, attached comments/decorators, Unicode and CRLF, long conditions,
merging windows, fallback statuses, preserving patch rows in both layouts, reset,
and a held parse released only after the visible file has actually drawn.

## Optimized viewer benchmark

Verdict: **unproven** — this is a context feature, not a measured speedup. On the
same host, mean first-frame time changed by +1.47 ms (+17.9%) in unified mode
and -0.25 ms (-2.5%) side by side. Background coloring completion increased
by 37.97 ms (+52.1%) and 42.04 ms (+56.4%). Host load differed between phases,
so these observations do not isolate the cost of the implementation.

[All eight raw reports](syntax-context-benchmark.json) come from two fresh
processes per layout per revision, on an Apple M2 Max running macOS 27.3.1
(26C91), with `optimised: true`. Before used the viewer and demo sources from
`ce2b00e94ffdc7fcc28075e19d34716b7ff4941a`; after enabled `.syntax()` with the
12-line budget. Both used the same 34,209-byte, 18-file corpus patch and base
contents, a 1400×1000-point viewport at scale 2, highlighting and moves enabled,
and the existing scroll/jump script. Each process began with empty in-memory
highlight caches. Bazel caches were retained throughout. Load averages were
10.77–13.93 before and 15.92–20.77 after.

The values below are means of the two runs, including the mean of each run's
95th-percentile timing. Memory is the benchmark's added process footprint after
scrolling and jumping. The script's end-of-document step count can change when
syntax context reveals additional rows.

| Layout       | Measurement          | Before |  After | Absolute change | Relative change |
| ------------ | -------------------- | -----: | -----: | --------------: | --------------: |
| Unified      | First frame, ms      |   8.21 |   9.68 |           +1.47 |          +17.9% |
| Unified      | Contents colored, ms |  72.80 | 110.77 |          +37.97 |          +52.1% |
| Unified      | Scroll p95, ms       |   1.22 |   1.44 |           +0.23 |          +18.5% |
| Unified      | Jump p95, ms         |   3.83 |   4.25 |           +0.42 |          +11.0% |
| Unified      | Added memory, MB     |  21.08 |  22.47 |           +1.39 |           +6.6% |
| Side by side | First frame, ms      |   9.95 |   9.71 |           -0.25 |           -2.5% |
| Side by side | Contents colored, ms |  74.48 | 116.52 |          +42.04 |          +56.4% |
| Side by side | Scroll p95, ms       |   3.05 |   1.94 |           -1.11 |          -36.5% |
| Side by side | Jump p95, ms         |   6.76 |   7.36 |           +0.60 |           +8.9% |
| Side by side | Added memory, MB     |  23.34 |  23.02 |           -0.32 |           -1.4% |

Generate the benchmark inputs with the collector's `--benchmark-dir <dir>`
option. Run `bazel run -c opt --remote_download_outputs=toplevel
//lib/swift/diff-viewer/Demo:diff_viewer_demo -- bench <dir>/benchmark.patch
--base-dir <dir>/base --output <report.json>`, adding `--mode side-by-side` for
that layout and `--context syntax` for the new policy. All eight invocations
completed with exit code 0. Background coloring completed later in every after
run; the held-parse test separately verifies that first-frame display does not
wait for it.

## Visual evidence

The Boss component harness rendered the real `PRDiffContent` in a headless,
never-presented window, before and after, in both light and dark appearances.
The target file was prefetched below an introductory file, then scrolled into
view after preparation. This exercises the policy for a file not yet displayed.
The snapshot title and commit labels are fixture metadata, not a live PR.

The four paired states cover the flag-list addition from #5800 in
`engine_meta.rs`, an isolated match-arm edit inside the long
`prepare_device_recreate` function from #5871, a compact annotated Rust test,
and the flag-list patch with missing base contents. Two further images show
Code context disabled. All 18 images were registered by the harness with
`--attach`; images are not checked into the repository.

The inspected images show the flag-list's `matches!` condition and enclosing
function, a 31-line expandable gap between the long function's opening and its
change, and the complete test with its comment and attribute. Missing contents
and the disabled setting both retain the original patch context.
