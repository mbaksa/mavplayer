# C.B.14 Linux bitrate baseline, 2026-12-09

The release CLI scanned the original Sony C0279 and C0011 recordings from
local NVMe copies and an SMB-mounted NAS. The local copies were made from
the NAS and matched the SHA-256 values in the [camera baseline](../2026-12-03-camera/README.md).
Each path had one warmup and six measured cache miss/hit pairs, with the
path order reversed every round. See the [benchmark instructions](../../BENCHMARKS.md#bitrate-packet-scan-cb14).

| Stream and width | NVMe miss median (range), ms | NAS miss median (range), ms | NVMe / NAS hit median, ms | Peak RSS miss / hit, MiB | Cache file, KiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| C0279 video, 250 ms | 481 (478–486) | 2703 (479–4931) | 75.7 / 75.1 | 115.9 / 65.8 | 24.4 |
| C0279 audio, 1000 ms | 483 (479–498) | 2703 (477–4911) | 74.2 / 76.3 | 115.8 / 65.8 | 6.7 |
| C0011 video, 1000 ms | 253 (251–274) | 252 (252–264) | 74.2 / 74.0 | 92.6 / 65.5 | 14.7 |

Peak RSS is the largest process peak observed across both paths for each
phase. Cache size is the median local entry size. Hit time includes process
startup and JSON output. OS page-cache and NAS cache state were uncontrolled,
and C0279 NAS misses varied widely within each stream. These timings describe
CLI behavior under the observed cache conditions. UI and cancellation latency
were outside the measurement.

The C0279 audio scan took about the same time as the video scan even though
it counted about 91 times fewer payload bytes. Both commands walk the
container's interleaved packets and count only the selected stream.

| Stream | Bins verified | Packets | Payload bytes | Mean, Mb/s | P95, Mb/s | Peak, Mb/s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| C0279 video | 300 | 1872 | 1,310,338,885 | 139.77 | 185.03 | 228.75 |
| C0279 audio | 75 | 3588 | 14,376,960 | 1.53 | 1.54 | 1.54 |
| C0011 video | 176 | 4380 | 1,171,006,053 | 53.23 | 62.62 | 64.97 |

Every bin matched the independent FFprobe calculation for packet count and
payload bytes. All payload bytes had timestamps, and cache hits returned the
same results as fresh scans. Rates use nominal bin widths, including partial
edge intervals. C0011 spans 176 one-second bins for approximately 175.2
seconds of footage.

Raw reports: [C0279 video](c0279-video-250ms.json),
[C0279 audio](c0279-audio-1000ms.json), [C0011 video](c0011-video-1000ms.json).
In each JSON file, `primary` is NVMe and `comparison` is NAS.

Provenance: Linux x86_64, Intel Core Ultra 7 265K, FFprobe 9.0.3,
commit `1de8285a481babac8bb545a0a904d27e977cf3d2`.

## Cancellation latency

The Linux release benchmark used C0279 video with 1000 ms bins and 12 samples
per source and cancellation anchor. It measured from setting the worker's stop
flag to the bitrate command returning.

| Stop request | NVMe median (range), ms | NAS median (range), ms |
| --- | ---: | ---: |
| About 1 ms after the checkpoint before FFmpeg open/probe | 183.68 (182.31–196.05) | 183.07 (182.34–214.83) |
| About 20 ms after the checkpoint before the first packet read | 0.06 (0.04–0.23) | 11.03 (4.24–18.77) |

The scanner checks the flag before entering FFmpeg open/probe and again
before the first packet read. A stop during open/probe waits until FFmpeg
returns. During the packet loop it checks between reads. The analysis panel
waits for the old worker to return before starting a replacement scan, so
the opening-phase delay can also delay a rapid stream switch in the panel.
The benchmark used default worker scheduling and excluded UI event and
render time. Cache state at the OS and NAS was uncontrolled.

All 48 cancellations returned the expected error and left the application
cache empty. On both paths a subsequent retry stored the report and the
next call hit it. See the [raw cancellation results](c0279-cancellation.json)
and [benchmark instructions](../../BENCHMARKS.md#bitrate-cancellation-latency).

### FFmpeg interruption experiment

The temporary implementation passed the panel's atomic stop flag to
FFmpeg's `AVIOInterruptCB` before opening the input. The benchmark kept
both cancellation anchors and all cache checks from the first run. The same
NVMe and SMB copies of C0279 were used, with 12 samples per path and anchor.
The experimental build passed all 48 cancellation checks and both cache retries.

| Stop request | NVMe median with callback / repeated control, ms | NAS median with callback / repeated control, ms |
| --- | ---: | ---: |
| During opening or probing | 192.72 / 193.22 | 192.81 / 194.10 |
| After the packet loop starts | 0.04 / 2.10 | 13.37 / 13.70 |

During opening or probing, the NVMe samples ranged from 191.47 to 194.87 ms.
One NAS sample returned in 0.12 ms, and the other 11 took longer than 190 ms.
The benchmark covers opening and stream probing together; it does not locate
which part of that work delays most cancellations. The repeated control
after reverting the callback had nearly the same opening-phase medians.
The packet-loop timings varied between the original and repeated controls.
See the [experimental raw samples](c0279-cancellation-interrupt.json)
and [repeated control](c0279-cancellation-control.json).

## One demux pass for video and audio

The Linux release CLI analyzed C0279 streams 0 and 1 at 1000 ms, using
`--scan-bitrate-streams 0,1` for one pass and two `--scan-bitrate`
invocations for the baseline. Each path had one warmup and six timed
comparisons, with each operation going first three times. The source order
was reversed after each round. The single-stream
commands started with an empty application cache each time. The combined
command bypassed it.

| Source | Separate median (range), ms | One-pass median (range), ms |
| --- | ---: | ---: |
| NVMe | 949 (946–954) | 474 (470–475) |
| NAS | 953 (944–5384) | 474 (469–4908) |

Both approaches produced identical packet reports, bins and statistics.
FFprobe independently matched packet counts and payload bytes in all 150
bins across the two streams. The video stream contained 1,310,338,885
payload bytes and the audio stream 14,376,960 bytes. Peak process RSS was
116 MiB across the separate invocations and 115 MiB in the combined case.
An independent Matroska fixture combined B-frame video with audio offset
by 1.25 s. It also matched FFprobe and the separate scans, at 250 ms.

The timings include CLI startup and output and, for the two separate
commands, cache writes. The NAS ranges include substantially slower runs
under uncontrolled OS and NAS cache conditions. See the [raw multi-stream
results](c0279-streams.json) and [benchmark instructions](../../BENCHMARKS.md#multiple-bitrate-streams).

### Shared cache

The batch command now reads and writes the same per-stream entries as
the single-stream command. A repeat on C0279 compared the two CLI paths
using separate fresh cache directories for misses and reusing each directory
for hits. Both operations wrote two reports on a miss and loaded both on
a hit. Each source had one warmup and six timed comparisons, balanced for
which operation went first.

| Source | Cold separate / batch median, ms | Warm separate / batch median, ms |
| --- | ---: | ---: |
| NVMe | 955 / 476 | 146 / 73 |
| NAS | 951 / 474 | 148 / 73 |

Timings include startup and JSON output. Only one CLI invocation is needed
for a batch cache hit. OS and NAS cache state was uncontrolled, and the
slowest NAS batch miss was 4907 ms. All reports agreed with the single-stream
and FFprobe results.

A separate CLI check with a two-stream Matroska fixture exercised mixed
hits and misses, reuse in both directions, repair of a damaged entry,
invalidation after replacing the source, and fallback when cache storage
was unavailable. See the [raw shared-cache results](c0279-streams-cache.json).

## Reusing stream reports for Combined bitrate

The Linux release CLI read the same SHA-256-verified C0279 file from a local
NTFS volume. For each bin width, `--scan-bitrate-streams 0,1` populated the
per-stream cache. Each selection then had one warmup and eight measured
pairs, alternating which path went first. The scan ran
`--scan-bitrate-total`. The reuse path loaded the selected reports with
`--scan-bitrate-streams` and summed packet counts and payload bytes by bin
index in Python.

| Bin width | Selected streams | Fresh scan median, ms | Cached reports and sum median, ms |
| ---: | --- | ---: | ---: |
| 1000 ms | Video + audio | 523.91 | 72.97 |
| 1000 ms | Video | 527.04 | 73.58 |
| 1000 ms | Audio | 531.48 | 74.23 |
| 250 ms | Video + audio | 534.30 | 75.32 |
| 250 ms | Video | 535.84 | 75.18 |
| 250 ms | Audio | 529.59 | 73.96 |

Every cached report had the same bin width and origin as its corresponding
aggregate. The sums matched the fresh scan for every bin, the occupied
range, the packet and payload totals and the untimestamped totals. The
250 ms video and audio aggregate also matched the
[previous FFprobe-verified report](c0279-total-250ms.json).

Timings include CLI startup and JSON I/O and parsing. The reuse timings
include merging the bins. OS page-cache state was uncontrolled. The benchmark
covered prefilled caches and CLI execution. Sources without a container
start can use stream-specific origins in per-stream reports. Reuse by bin
index requires compatible origins. See the [raw samples](c0279-combined-cache-reuse.json).
