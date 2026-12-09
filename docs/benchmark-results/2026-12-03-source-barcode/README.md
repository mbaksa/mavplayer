# C.6.4 source barcode baseline

The [source barcode benchmark](../../BENCHMARKS.md#source-barcode-matrix-c64)
ran 18 release cases with one warmup and three measured miss/hit pairs each.
The [CSV summary](summary.csv) and per-case JSON reports retain all timings
and counters. The application cache was isolated under system temp on tmpfs.
OS cache state was uncontrolled. The reports record the Linux host and linked
FFmpeg version.

The 640×360 source was the 59 s, GOP 12 duration fixture. The 4K source was
8 s. Both used FFmpeg `testsrc2` at 25 fps, Matroska, MPEG-4 Part 2, quality 5,
GOP 12, disabled scene cuts, zero B frames, one encoder thread, YUV 4:2:0,
and no audio.

| All eight algorithms | Shared miss | Separate miss | Shared / separate targets | Shared / separate seeks |
| --- | ---: | ---: | ---: | ---: |
| Standard sample grids | 1.036 s | 2.210 s | 240 / 1920 | 105 / 840 |
| Mixed sample grids | 1.998 s | 2.692 s | 1800 / 2760 | 415 / 763 |

The mixed configuration uses Low for Average Color, High for Compressed
Frames, Ultra for Frame Difference, and Standard for the other five modes.
Shared generation cut median miss time by 53% for the common grid and 26%
for mixed grids. The eight Standard algorithms measured individually took
238–331 ms each.

At 640×360, Compressed Frames took 200, 321, 510 and 872 ms across Low,
Standard, High and Ultra sampling at the same output dimensions. At Standard
sampling, increasing output from 1920×32 to 7680×128 raised cache size
from 246,025 to 3,932,426 bytes and cache read time from 0.219 to 4.215 ms.

At 4K with 120 targets, Average Color and Frame Difference each delivered
119 frames to the analysis callback. Median generation times were 3.052 s
and 3.307 s. Process peak RSS was about 146 MiB and 210 MiB, respectively.
Frame Difference retains a preceding RGBA frame and clones the current
frame before replacing it. The RSS figures cover the full process lifetime.

These runs measured source barcode timing and cache reads. Image equivalence
between shared and separate output, comparison with legacy thumbnail-derived
barcodes, and HDR and rotation fidelity remain unmeasured.

## C.6.6 Frame Difference buffer reuse

Frame Difference now copies each accepted frame into the existing previous
frame buffer when its capacity is sufficient. The Linux release comparison
used the same 8 s 4K source and Low sampling profile, with one warmup and five
measured pairs in each process.

| Version | Generation median | Generation range | Peak process RSS |
| --- | ---: | ---: | ---: |
| Before | 3320.83 ms | 3314.12–3363.60 ms | 212.00 MiB |
| After | 3324.44 ms | 3312.34–3370.57 ms | 180.59 MiB |

Peak RSS fell by 31.41 MiB and the generation ranges overlap. Each run
published 119 source samples and wrote 7923 cache bytes. A regression test
checks the calculated barcode pixels across consecutive frames and after
a change in frame dimensions. The benchmark reports are available for
[before](frame-difference-reuse/mavplayer-frame-difference-before.json) and
[after](frame-difference-reuse/mavplayer-frame-difference-after.json).
