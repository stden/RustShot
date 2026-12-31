# 0009 — RustShot algorithm checks in Lean 4

## Objective

Reduce repeated work in monitor placement, interactive drawing, latency reporting
and duplicate detection. Preserve monitor and tie order, rendered pixels,
percentile ranks, caller input order and the set of reported clones. Keep an
executable Lean specification for each algorithm family and compare the Rust
implementations with simple reference results in tests.

## Cost model

Count fixed-width arithmetic, pixel operations and indexed memory accesses.
Exclude waiting, scheduling, external codecs and OS calls. The bounds describe
the Rust implementation. Lean lists sometimes specify order where Rust uses
vectors, channels or hash tables.

| Operation | Time and space | Contract |
| --- | --- | --- |
| Latency over n samples | O(n) time and O(n) scratch for the public API | Copy once. Select p95, select p50 strictly below the pivot unless n = 1, and scan the upper tail for the maximum. For n > 0 the primitive input lengths sum to 2n − 1. Assume linear selection. |
| Layout of m monitors | O(m²) worst-case upper bound and O(m) space | A queue propagates known origins. Each fallback sweep builds per-axis minimum ends and maximum starts. Reject impossible neighbors in O(1) and refresh the bounds as each origin becomes known. At most 2m full neighbor scans can succeed. |
| Known native origins or X11 | O(m) placement and O(m) space | Keep native positions, or recover X11 coordinates directly from the display scale. Gaps do not require adjacency. A failed capture retains its slot for layout and drops out of cursor selection. |
| Redraw scheduling | O(e + m) marking for e events including flag growth, O(d) to drain d dirty monitors, O(m) storage | Dense monitor indices and amortized vector pushes preserve first-seen order and coalesce repeated marks. |
| Overlay on a W × H surface | O(1) unchanged, O(H) horizontal crosshair motion, O(W) vertical, O(W + H) diagonal or drag, O(WH) full redraw | With buffer age one and unchanged size, restore the moving line, draw its replacement and repair the old intersection. Clear padding and repaint fully on resize or stale buffers. |
| Windows presentation | One bounding blit for nonempty damage | For two in-bounds crosshairs the horizontal strip covers (abs(dx) + 1) × H pixels and the vertical strip covers W × (abs(dy) + 1). Diagonal motion may cover the whole frame. |
| Duplicate detection | O(o + i) interval comparisons and O(1) extra space per pair of sorted reports of lengths o and i | Advance one cursor on each comparison, retaining matches. Count at most five distinct source lines per statement. The bound excludes parsing, seed extension, sorting and the number of candidate pairs. |

## Algorithm map

| Lean source | Rust sources | Algorithms and checks |
| --- | --- | --- |
| [Selection](../../formal/Selection.lean) | selection.rs | Cursor priority, capture failures, DPI, layout propagation, normalization, recording containment, pointer events, damage, buffer reuse and scheduling. `possible_exact` characterizes eligible neighbors. `moveLine_matches_render` and `redraw_matches_render` check pixel equivalence. |
| [Control](../../formal/Control.lean) | cli.rs, main.rs, tray.rs, hotkeys.rs, settings_dialog.rs, child_process.rs, folder.rs, latency.rs | Startup and tray lifecycle, CLI routing, clipboard and save ordering, bounded FIFO admission and draining, settings polling, rollback, child lifetimes, recording control, folder opening, timing and nearest ranks. Equal stamps avoid a settings read. Registration compares O(k²) pairs for k bindings. |
| [Media](../../formal/Media.lean) | capture.rs, selection.rs, record.rs, selection_clipboard.rs, tray.rs | O(p) packing, cropping, row conversion, encoding preparation and pipe transfer for p pixels. Check the 512 MiB transfer limit, GDI dimensions, Rust allocation limits and the capacity returned by Media Foundation. Model writer selection, missed frame slots, timestamps, bounded capture buffers, sample reuse, save paths and icon generation. Frame preparation costs O(fp) for f frames. |
| [Runtime](../../formal/Runtime.lean) | simd.rs, gdi.rs, clipboard.rs, settings_dialog.rs | AVX2 and SSSE3 lane masks, scalar tails, exact row coverage, GDI cleanup order, clipboard ownership and dialog validation. Vectorization preserves linear pixel work. |
| [Settings](../../formal/Settings.lean) | settings.rs, settings_dialog.rs | Top-level field scanning, quoting, normalization, defaults and round trips of unknown fields. Dialog saves preserve the latest shortcuts and unknown fields. Scanning is linear in input bytes for a fixed schema. Retaining arbitrary extra keys also incurs ordered-map insertion costs. |
| [Portal](../../formal/Portal.lean) | portal.rs | Backend selection, request handles, signal filtering, timeout and error policies, and linear percent decoding of file URIs. |
| [Verification](../../formal/Verification.lean) | ci.yml, mutations.yml, main-ruleset.json | Pull requests require successful checks on the current revisions, including mutation tests on changed Rust lines. Pushes to main and manual runs check the full mutation set separately. |
| [Coverage](../../formal/Coverage.lean) | mise.toml, LLVM JSON export | `complete_iff` proves that a passing report has a positive line count, reconciles with the per-file counts and covers every reported executable line. Integer counts avoid rounding errors. |
| [Duplicates](../../formal/Duplicates.lean) | tools/check_duplicates/src/main.rs | Capped line collection, seed keys, extension, first-path filtering and maximal reports. `sweep_correct` proves equivalence to nested search for locations ordered by path and start. `sweep_bound` counts comparisons. |
| [Shared bounds](../../lean/RustShot.lean) | Cross-module contracts | Partition cost, scheduling invariants, layout budget, ordered parallel capture, pixel indices, transfer sizes, frame geometry and bounded save queues. `layoutBound` assumes at most m dequeues, 2m + 1 fallback sweeps and 2m successful searches. |

## Tray lifecycle

- `startupLaunchIff` characterizes when startup hands registered shortcuts to
  the event loop. The Windows settings child bypasses argument parsing. Linux
  initializes GTK first. The tray reads the file stamp before loading settings.
- `dispatchThroughExit` and `tickStopsAtExit` preserve the unread suffix after
  the first Exit and suppress the next wake. Without Exit, `tickSchedulesWake`
  dispatches the full batch and schedules the platform deadline.
- `firstFailureStillStopsRecorder` checks that a selection shutdown error
  leaves the recording stop attempt intact. `joinPreservesWaitingJobs` checks
  FIFO order under normal worker completion, including failed writes.
  `secondCloseIsEmpty` rules out repeated cleanup when the tray is dropped.

## Acceptance and limits

- Run `rtk proxy mise run lean`. The [shared runner](../../ci/check_lean.py)
  checks both source directories with Lean 4.30.0 and treats warnings as errors.
  GitHub Actions invokes the same runner. Keep proofs free of placeholders.
- Run `rtk proxy mise run test` with ffprobe on PATH on Windows. Compare
  percentile results with sorted ranks, layout eligibility with an exhaustive
  scan, incremental drawing with full rendering, and interval containment
  with nested search. Include ties, clipped edges, stale buffers and gaps.
- Run `rtk proxy mise run lint` and `rtk proxy mise run duplication`.
- To check the 100% line coverage goal, run `rtk proxy mise run coverage` and then
  `rtk proxy mise run coverage:verify` on the same checkout. The second command
  checks the existing report and fails on missing lines or inconsistent counts.
  Each report describes only the files and lines instrumented for that build.
  The check is independent of the merge policy and mutation tests.
- Lean checks independent models on representable inputs. Exact scale ratios
  approximate floating-point DPI arithmetic. File stamps cannot distinguish
  edits with identical length and modification time. Native handles, SIMD
  instruction semantics, external calls and codec outcomes are model inputs.
  Rust tests and platform checks establish correspondence with the executable.
