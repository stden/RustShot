# Overlay redraw and cache budgets

The reference redraw target is **below 16.7 ms per frame for 60 FPS**. The
interactive renderer caches a packed `Vec<u32>` background and restores only
the previous crosshair lines or selection border before drawing the next one.
A first frame, changed surface dimensions, or invalidated damage state copies
the full background. The pixel layout and renderer are unchanged by this work.

## Reproduce the measurements

```bash
cargo test --lib test_overlay_packed_cache_bytes
cargo test --lib test_overlay_cache_
cargo test --example overlay_budget
cargo run --release --example overlay_budget -- 200 20
cargo bench --bench benchmarks -- overlay_4k_budget --sample-size 10 --warm-up-time 0.1 --measurement-time 0.2 --noplot
```

The example takes optional sample and warmup counts, in that order. It reports
individual `Instant` measurements with nearest-rank p50/p95 and worst. Warmups
and initial frame setup are excluded from incremental crosshair/drag samples.
Cache rebuild includes packing RGBA into a new allocation, a full-frame draw
with default damage, and dropping the new cache. Surface dimension changes
alternate between 3840×2160 and 3840×1800 using one preallocated frame buffer.

Criterion runs the same production packer and renderer, with a bounded group
for 4K, a synthetic 125% DPI stride mismatch (3840×2160 source, 3072×1728
surface), and a resized 3840×1800 surface. The mismatch models differing source
and surface dimensions; it does not simulate monitor scaling or a compositor.
The existing full-render benchmarks remain available for comparison.

These measurements are GUI-free CPU work. They exclude screenshot acquisition,
event delivery, `softbuffer` buffer acquisition/presentation, platform backing
buffers, compositing, display refresh and cursor-to-photon latency. They cannot
establish Windows, GNOME or KDE frame rates. No desktop/display is required.

## Backing allocation budget

Packed cache storage is `width × height × size_of::<u32>()`, checked for
arithmetic overflow by `overlay_packed_cache_bytes`. The example records actual
`Vec::capacity()` backing bytes separately from logical length. Allocator
metadata, allocator size-class rounding, resident memory, graphics-driver and
OS-owned surface buffers are outside this accounting. It does not install a
global allocator or count every process allocation.

| Scenario | Packed cache expected | CPU output frame expected | Combined expected |
| --- | ---: | ---: | ---: |
| 3840×2160 | 33,177,600 B (31.64 MiB) | 33,177,600 B (31.64 MiB) | 66,355,200 B (63.28 MiB) |
| 3840×2160 → 3072×1728 | 33,177,600 B (31.64 MiB) | 21,233,664 B (20.25 MiB) | 54,411,264 B (51.89 MiB) |
| 3840×2160 → 3840×1800 | 33,177,600 B (31.64 MiB) | 27,648,000 B (26.37 MiB) | 60,825,600 B (58.01 MiB) |

The CPU output `Vec` is a stand-in for the writable surface used by production.
Production owns one packed background per captured monitor and uses platform
surface buffers; the table does not assert a particular softbuffer allocation
count. Multiple monitor caches add their physical pixel areas. The benchmark
also keeps a 33,177,600-byte RGBA source to repeat packing. That is input staging
for this harness, not an extra permanent production cache. The example drops
its old cache before measuring rebuilds; during a real replacement, retaining
old and new caches simultaneously would temporarily add another cache's bytes.

## Correctness across dimension changes

Pure tests compare incremental output against a fresh full render after a
surface shape changes, including equal-area dimensions. Existing tests cover
surfaces narrower/wider than the image and out-of-range DPI cursor coordinates.
Captured images stay immutable during selection. A caller replacing an image
must reset `OverlayDamage` to its default before drawing the new packed cache;
the image-dimension regression test covers this with an unchanged surface and
cursor. Surface dimensions automatically invalidate the previous frame.

No smaller pixel layout or cache optimization is introduced without evidence
that the current representation causes an unacceptable budget on a target
system.
