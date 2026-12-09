# C.6.5 playlist hover CPU baseline

The [hover benchmark](../../BENCHMARKS.md#playlist-hover-cache-traces-c65)
ran on Linux release builds with the synthetic 59 s and 601 s duration
fixtures. Both are 640×360 MPEG-4 Part 2 videos at 25 fps with GOP 12.
The isolated cache used system temp storage and held 80 or 480 JPEGs.
The [summary](summary.csv) groups latencies by action. Raw reports are
available for [59 s](59s.json) and [601 s](601s.json).

| Fixture | Compatible lookup | Full compressed load | Index portion | Median single JPEG read | Median JPEG decode |
| --- | ---: | ---: | ---: | ---: | ---: |
| 59 s | 0.064 ms | 1.110 ms | 0.023 ms | 0.011 ms | 0.493 ms |
| 601 s | 0.062 ms | 6.845 ms | 0.031 ms | 0.015 ms | 0.485 ms |

During the 601 s reversal trace, the 256 MiB budget retained a small window.
127 of 128 requests refilled it, with a 7.65 ms median and an 8.07 ms p95
among refills. Both larger budgets prefetched all 480 images once. The
prefetch took about 419 ms and retained 421.9 MiB of pixels. The following
127 requests used those retained images. With 80 images, the 59 s source
fit all three limits and its corresponding prefetch took about 70 ms.
Refill times exclude the separately recorded initial window.

The source is already cached and the driver runs synchronously. These CPU
measurements leave open how the one-time prefetch affects the UI, as well
as multi-item eviction, GPU uploads, and concurrent generation.

## Playlist transitions

The [retention trace](playlist-retention.json) visited three distinct cache
keys A → B → C three times. Each key referenced a local hard link to the
same 601 s synthetic fixture and had 480 JPEGs. Full prefetch was allowed to
finish before each switch. Reads count application cache operations on a
warm system and may be served by the OS page cache.

| Budget | Reused visits / total | Index reads | JPEG reads | Peak retained full-set pixels | Median first preview on miss | Median whole miss |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 256 MiB | 0 / 9 | 18 | 4320 | 0 MiB | 15.57 ms | 15.57 ms |
| 1 GiB | 0 / 9 | 18 | 4320 | 843.75 MiB | 9.16 ms | 304.13 ms |
| 2 GiB | 6 / 9 | 6 | 1440 | 1265.63 MiB | 9.03 ms | 299.55 ms |

At 256 MiB, each visit published a small window. At 1 GiB, two decoded
sets fit and the third displaced the least recent set before its next
visit. At 2 GiB, all three sets stayed resident and the six revisits
made no index or JPEG reads. The medians describe one run on this host.
Preview publication and retained image selection were measured on the CPU.

## C.6.6 reuse across overlapping hover windows

The [four raw traces](reuse/) ran with reuse disabled, enabled, enabled,
then disabled on the same 601 s fixture. All four selected identical
timestamps for every corresponding request. The 256 MiB results are below.

- Sequential trace decoded 472 JPEGs per pass, down from 567. Median
  refill time across the two passes fell from 5.29 ms to 4.44 ms.
- Random trace decoded 1135 JPEGs per pass, down from 1139.
- Reversal trace decoded 1143 JPEGs per pass in either configuration.

On full prefetch, 7–9 of 480 images were already available. Prefetch
latency varied between invocations. The JPEG counts show the amount of
work saved for this fixture. The timings cover the synchronous CPU path.
A regression check compares timestamps and decoded pixels for an
overlapping window and exercises cancellation. The playlist test also
checks that retained images keep their identity when a window is published.
