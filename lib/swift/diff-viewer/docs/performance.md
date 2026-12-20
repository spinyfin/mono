# Performance

Results against the [design targets](../../../../tools/boss/docs/designs/standalone-native-diff-viewer-component.md#performance-targets), re-recorded December 17–18, 2026. The original noisy measurements are available in [PR #5223](https://github.com/spinyfin/mono/pull/5223). [Raw reports for every run](performance-results.json) accompany these tables.

## Verdict

**Swift colouring still misses the 100 ms target:** 142.95 and 142.20 ms for a 2,996-line file, compared with 193.67 and 247.73 ms before. The observed median fell 78.13 ms (35.40%), but the size of the elapsed-time improvement is **unproven** because machine load varied. Parsing and query processing alone take 120.95–122.56 ms across the two complete file sides. Meeting 100 ms reliably requires changing that path, not further tuning attribute conversion.

**Retained span storage is bounded:** after visiting all 1,153 files, the view holds 42,708 bytes of span-array capacity instead of 9,968,424 bytes, a reduction of 9,925,716 bytes (99.57%). Total physical-footprint growth was 124.88 → 77.63 MB (47.25 MB / 37.84% lower), an observation rather than a controlled allocator measurement.

**Elapsed-time targets remain unconfirmed under shared-machine load.** Some individual runs pass and others miss; the tables report both. Work bounds are unchanged. Uncoloured memory remains below the 30 MB large-patch and 100 MB stress-patch targets in both layouts.

## Move detection

Move matching runs off the main thread after the first frame, with a 200 ms wall-clock budget and a 5,000,000 comparison budget. The matching loop consults both bounds, skips a line that repeats more than 32 times on either side, and gives up after 10,000 candidate runs. Exceeding any of those leaves the plain added/removed diff. First paint does not wait for the overlay, and applying it does not change row heights. The existing demo `bench` command honours `--moves on|off` and reports `moveDetectionMS`, `overlayApplyMS`, `firstFrameMS`, and `longestMainThreadBlockMS`.

**Verdict: no measurable change** to first paint or the longest main-thread block when the overlay is on. Detection is after the first draw; unit tests no longer assert wall-clock limits.

Recorded 2026-12-19 with `bazel run -c opt //lib/swift/diff-viewer/Demo:diff_viewer_demo -- bench … --highlight off` on Apple M2 Max, macOS 27.0.1 (26A434), 1400×1000 at 2×, unified, colouring off. The mixed patch is 200,000 hunk lines (100k deletions + 100k additions): 90,000 unique 1:1 moves, 9,800 unique-only lines per side, and 200 copies of one decoy line on both sides.

| Input / `--moves` | Load | First frame | Longest block | Detection | Overlay apply |
| ----------------- | ---: | ----------: | ------------: | --------: | ------------: |
| Mixed 200k / on   |  3.7 |        84.1 |          6.68 |     212.3 |             0 |
| Mixed 200k / off  | 5.84 |       65.25 |          6.61 |         — |             — |
| PR #5253 / on     | 5.45 |       17.93 |         15.31 |     10.09 |          0.03 |
| PR #5253 / off    | 4.77 |       20.16 |         17.41 |         — |             — |

Times are milliseconds. The mixed-on detection (212.3 ms) exceeded the 200 ms budget, so the overlay was empty as specified; overlay apply of that empty result is 0 ms. First-frame 84.1 vs 65.25 on that patch tracks parse (76.47 vs 58.47) under different one-minute loads, not matching. Longest main-thread block is 6.68 vs 6.61. On the PR #5253 extract, first frame and longest block are not worse with moves on, detection is 10.09 ms, and overlay apply is 0.03 ms.

`DiffMoveDisplayTests.testTheOverlayArrivesAfterFirstPaintWithoutChangingHeight` still checks that the first bitmap is empty of moves and that height is unchanged after the overlay arrives. Pair counts for the extract (`cost.rs`→`cost_runtime.rs` 439, `tests.rs`→`test_source.rs` 101, `history.rs`→`cost_runtime.rs` 90) live in `MoveDetectionTests`, not in elapsed-time assertions. The 439 is the 437-line `cost.rs` deletion hunk plus two remainder lines recovered after a longer overlapping run is accepted; trivial stretches stay excluded.

An additions-only 200,000-line patch still yields no tokens to match (`collectTokens` returns before matching). That case is a correctness test, not a timing claim.

## Conditions and method

Apple M2 Max, 64 GB, macOS 27.0.1 (26A434), optimised build, 1400 × 1000 point viewport at 2×. Every command exited successfully. Each report is a fresh demo process with cold application/highlighter caches; Bazel action, disk and remote caches were preserved. Runs were sequential on the same machine. No quiet-machine wait was used; loads are recorded rather than treating quietness as a gate. There are two Swift runs per version and one run per patch/layout/highlight configuration, not repeated-run medians for the patch results.

The benchmark workload is unchanged: an unpresented window, 400 scroll steps of one eighth of the viewport in eight runs, then a jump to every file. Each jump settles outstanding colouring. Draw timings omit the window server, compositing and layer handling; layers are measured separately for memory. The added-memory metric is physical-footprint growth from an empty viewport to the end of the script. Peak memory includes temporary capture bitmaps and is not used as the retained-memory result.

New reporting adds phase durations and retained span-array capacity; it does not move the start/end of any existing measurement. Phase totals are captured after opening settles, while span capacity is read after the entire traversal. `SyntaxProfile` is enabled only by the benchmark. The instrumented baseline uses the original per-token name lookup and `QueryCapture` sorting, and disables both span-cache limits, retaining every visited file. Both versions use the same profiling and span accounting. The baseline is a behavioural comparison, not a byte-identical build of the parent: it uses the new cache container without eviction.

## Reproducing the inputs

```sh
jj diff -r e9ebb53618cf --git > large.patch
jj diff --from 4c5008cd29e6 --to 1b3b742cf66e --git > stress.patch
bazel run -c opt //lib/swift/diff-viewer/Demo:diff_viewer_demo -- bench large.patch --output large.json
bazel run -c opt //lib/swift/diff-viewer/Demo:diff_viewer_demo -- bench stress.patch --output stress.json
```

Repeat with `--mode side-by-side`, and each layout with `--highlight off`. The large patch has 6,387 lines / 30 files / 265,072 bytes; stress has 207,692 lines / 1,153 files / 9,727,336 bytes. Neither patch benchmark supplies base contents, matching the previous experiment.

For Swift, obtain `tools/boss/app-macos/Tests/BossTests/WorkCardStatusTests.swift` at `23b96f41e8d44750d04861ac463e0204857d09c6` using `jj file show`. Preserve its 2,996 lines, append ` // benchmark change` before the newline of every tenth line (1-based), and make a three-context-line unified diff with Python `difflib.unified_diff`, paths `a/sample.swift` and `b/sample.swift`, preceded by `diff --git a/sample.swift b/sample.swift`. This keeps the earlier file and every-tenth-line mutation scheme; the old report did not preserve the exact mutation text, so comparisons here use the newly generated input on both versions.

```sh
bazel run -c opt //lib/swift/diff-viewer/Demo:diff_viewer_demo -- bench swift.patch --base swift.base --output swift.json
```

Input SHA-256 values:

- `large.patch`: `61a18031d199f7deb10b463af682f0ac63cb121bf278ba3618454ff52ac0e631`
- `stress.patch`: `5cbfcf636ebda38d55f6a71b8af2309799ec159435a194c1b51ff9c17f59070c`
- `swift.patch`: `fac0d0cb909baa63883d852cd8016c5d20cd71d26dd63fc5b9810f0cc9e89725`
- `swift.base`: `e6b99d63a0509d4e46602dc4ba133efb9e9bd731d1c7343d03adc128f72629fa`

## Swift phase profile

Durations are milliseconds. Full-file phases total both old and new sides. Grammar and hunk work happen before the base contents arrive, so they are reported separately and must not be added to the contents-to-colour time. Attribute conversion/layout includes the initial viewport and colour redraw. Offsets include both hunk and full-file work. Small unlisted costs include patch validation, mapping spans to diff lines, scheduling and redraw.

| Phase                           | Before 1 | Before 2 | After 1 | After 2 |
| ------------------------------- | -------: | -------: | ------: | ------: |
| Full-file parse                 |     43.7 |    54.91 |   42.02 |    43.8 |
| Query and predicate resolution  |    77.09 |    97.52 |   80.54 |   77.15 |
| Prepare capture ranges/colours  |        — |        — |    1.32 |    1.19 |
| Sort captures                   |    19.01 |    28.27 |     1.5 |    1.57 |
| Paint byte colours              |    37.26 |    47.44 |     2.1 |       2 |
| Compact into line spans         |     0.64 |     0.61 |    0.62 |     0.6 |
| Source conversion               |      0.3 |      0.6 |     0.3 |    0.33 |
| UTF offset maps (all)           |     2.51 |     3.52 |    2.42 |    2.62 |
| Attribute ranges                |     0.11 |     0.13 |    0.13 |    0.12 |
| Text layout                     |     1.17 |     1.54 |    1.56 |    1.29 |
| Grammar setup (before contents) |    112.3 |   198.74 |   116.5 |  112.06 |
| Contents to colour, target 100  |   193.67 |   247.73 |  142.95 |   142.2 |
| One-minute load                 |     14.1 |     8.61 |   13.61 |   15.71 |

The original hot paths repeatedly joined/split capture names, fetched node types, and called through tree-sitter to fetch ranges inside sort comparisons. `CapturePalette` resolves colours by query capture index, retaining Rust's numeric-literal exception. `PaintCapture` resolves the range once and sorts cached scalar keys with the same depth/location/name-component/pattern precedence and stable ties. Differential tests compare colours and ordering against `QueryCapture`, including overlapping captures, `@none`, unknown captures, Unicode and numeric literals.

The remaining dominant query phase includes tree-sitter traversal, SwiftTreeSitter capture construction (including capture-name components and metadata), and predicate evaluation. The measurements do not separate those internal costs. A lower-allocation query adapter or reuse of parse/query results between old and new sides would change this design and needs equivalent predicate, injection, cancellation and precedence semantics. This change keeps those semantics and explicitly records the target as missed. Colouring remains off the main thread. The old Rust timings are historical results in PR #5223; no new Rust timing claim is made here.

## Patch runs

All times below are milliseconds; every row is one complete run. The target for first frame is 50 on large and 300 on stress, opening block 16, scroll p95/worst 4/8, and jump p95/worst 25/25. A low p95 does not erase an over-target worst case.

| Patch / layout / colour     |  Load | First frame | Longest block | Scroll p95 / worst | Jump p95 / worst | Added MB |
| --------------------------- | ----: | ----------: | ------------: | -----------------: | ---------------: | -------: |
| large / unified / on        |  15.9 |       78.63 |         61.55 |       6.68 / 75.61 |      4.09 / 4.36 |    13.66 |
| large / unified / off       | 21.02 |       16.18 |         11.01 |        1.91 / 2.83 |      6.26 / 7.29 |      2.5 |
| large / side-by-side / on   | 21.38 |       13.23 |         12.37 |       6.8 / 202.92 |     9.59 / 13.13 |    13.72 |
| large / side-by-side / off  | 19.29 |       19.95 |         13.44 |        2.41 / 4.79 |      8.93 / 9.14 |     2.53 |
| stress / unified / on       |  28.3 |      774.27 |         17.73 |        2.08 / 5.87 |     7.34 / 64.99 |    77.63 |
| stress / unified / off      | 16.57 |      114.69 |         11.55 |       2.19 / 35.92 |      3.21 / 7.86 |    66.31 |
| stress / side-by-side / on  | 19.38 |      104.28 |          12.6 |        1.87 / 4.77 |     7.19 / 49.35 |       83 |
| stress / side-by-side / off | 16.15 |      102.61 |         11.78 |        1.21 / 1.81 |     5.11 / 29.32 |     66.3 |

The coloured large/unified run misses opening and scroll targets; large/side-by-side misses scroll targets. Stress/unified misses opening and worst jump; stress/side-by-side misses worst jump. These are observed misses at the stated load, not confirmed quiet-machine limits. Uncoloured stress/unified also has a 35.92 ms worst scroll step. No elapsed-time threshold or work-bound assertion was loosened.

## Retained memory and cache policy

The viewer now keeps an LRU of at most eight recent files and an estimated 4 MiB storage cost. Visible files and their prefetch neighbours are pinned: the active set can exceed either limit so an oversized visible file remains coloured. Leaving that set immediately makes it evictable. This bounds retention as navigation visits more files; it is not a hard cap on an arbitrarily large current viewport. Revisited files are recoloured. Computed diffs keep their geometry and full contents without recomputing or refetching them; patch-only files can request their base again.

`syntaxSpanBytes` sums `Array.capacity × MemoryLayout<SyntaxSpan>.stride` for the actual retained per-line arrays. It measures reserved span payload, not allocator RSS, dictionary overhead or the full-file highlighter's separate 64 MiB cache. Eviction cost additionally estimates array headers, dictionary capacity and entry overhead. Document snapshots and computed contents remain outside the span cache; this is not a bound on total viewer memory.

| Stress unified, same 1,153-file traversal | Load | Retained span bytes | Added footprint MB | With layers MB |
| ----------------------------------------- | ---: | ------------------: | -----------------: | -------------: |
| Unbounded baseline                        | 9.85 |           9,968,424 |             124.88 |         173.55 |
| Bounded cache                             | 28.3 |              42,708 |              77.63 |         126.38 |

The span reduction is a capacity measurement with the same visit sequence, cold application caches and fresh process on the same host. The footprint delta also includes parser/allocator lifetime effects; it must not all be attributed to span payload. The bounded side-by-side run retains 42,360 span bytes. The baseline and bounded Swift runs all retain exactly 207,228 span bytes, confirming that a single active file is not stripped of colour to save memory.

## Work and correctness validation

`bazel test //lib/swift/diff-viewer/Tests/...` passed all three suites: DiffModelTests, DiffHighlightingTests and DiffViewerTests. Cache tests cover LRU eviction, byte pressure, oversized active files, replacement/reset, recolouring on revisit, and preserving computed diffs without another contents request. Existing scroll/jump work-bound tests and their limits are unchanged.

| Coloured patch / layout | Max scroll rows / layouts | Max jump rows / layouts |
| ----------------------- | ------------------------: | ----------------------: |
| large / unified         |                     8 / 7 |                 55 / 53 |
| large / side-by-side    |                    8 / 13 |                 55 / 74 |
| stress / unified        |                     8 / 7 |                 55 / 53 |
| stress / side-by-side   |                    8 / 14 |                55 / 106 |
