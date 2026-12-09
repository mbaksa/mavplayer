# MavPlayer C.6.1 - opt-in benchmark baseline

This is the first benchmark infrastructure patch, not an optimization or a
cross-machine performance comparison. The ignored Rust test invokes the
production filmstrip or waveform generation and cache-reading functions. It
does not launch the player or modify existing cache directories. Each
repetition uses a unique cache under the system temporary directory; the
benchmark removes only its own directory after completion. No source media is
copied, removed, or included in results.

## Run (release profile)

Provide a local media fixture. The benchmark probes it using the linked FFmpeg
libraries outside the timed interval, bypassing the persistent metadata cache.
Duration, stream, codec, source video dimensions and linked FFmpeg version are
read automatically. No external `ffprobe` executable is needed.

```bash
MAV_BENCH_MEDIA=/path/to/fixture.mp4 \
MAV_BENCH_KIND=filmstrip MAV_BENCH_PROFILE=standard MAV_BENCH_RESOLUTION=standard \
MAV_BENCH_RUNS=5 MAV_BENCH_WARMUP=1 \
MAV_BENCH_LABEL=local-h264-1080p \
MAV_BENCH_COMMIT="$(git rev-parse HEAD)" \
MAV_BENCH_DIRTY="$(if [ -n "$(git status --porcelain)" ]; then echo true; else echo false; fi)" \
MAV_BENCH_OUTPUT=/tmp/mavplayer-filmstrip-auto.json \
cargo test --locked --release benchmark_media_cache -- --ignored --nocapture --test-threads=1
```

Choose a new output filename for each invocation; existing files are not
overwritten. For waveform benchmarks set `MAV_BENCH_KIND=waveform`; the audio
stream is selected automatically. Optional `MAV_BENCH_STREAM` overrides the
selection using FFmpeg's global stream index, and is checked for media type
and cover art. Optional `MAV_BENCH_DURATION` overrides the duration in seconds
used for the filmstrip sampling policy, not the actual decoded media duration.
The report records the probed duration and both override flags. The default
fixture kind is `real_media`; set `MAV_BENCH_FIXTURE_KIND=synthetic` for a
synthetic fixture. The dirty-tree flag is optional, caller-supplied provenance.
Supported filmstrip tiers: `low`, `standard`, `high`, `very_high`, `ultra`.
Request profiles independently; high-count/high-resolution combinations may
be rejected by production memory limits, which is an important observation,
not grounds for silently reducing quality.

## Output and measurement limits

- Schema version 4 produces JSON with raw per-run timings and cache bytes,
  median and min/max. A p95 is reported only with 20 or more measured runs.
- `miss` measures production generation plus cache publication and decoded
  result; `hit` measures its production cache-reading path. Cache bytes are
  counted after timing, so directory walks do not affect elapsed time.
- Warmups are included in raw data but excluded from summary statistics.
- `Instant` measures monotonic elapsed wall time. CPU time is process-wide user plus kernel time, sampled immediately outside each timed interval. The report-level value sums measured miss and hit deltas, excluding warmups; individual deltas may exceed wall time because FFmpeg uses multiple threads. Small values may round to zero due to OS counter granularity.
- Peak RSS is the OS process-lifetime high-water mark (Windows peak working set), not an isolated per-run allocation peak. It includes startup, probe and warmups. The report includes the pre-run high-water mark and per-run snapshots; never subtract high-water marks to estimate allocated memory. Run each profile in a separate test process with `--test-threads=1`.
- Linux/macOS use getrusage; Windows uses GetProcessTimes and K32GetProcessMemoryInfo. Unavailable counters are null. GPU memory is still null. CPU identity is best-effort OS metadata (Windows processor identifier, macOS hardware model fallback); `MAV_BENCH_CPU` overrides it. GPU identity may be annotated with `MAV_BENCH_GPU`.
  Storage can be annotated with `MAV_BENCH_CACHE_STORAGE`. Codec, resolution
  and FFmpeg version are measured metadata, not manual annotations. The initial
  probe can warm the OS page cache; it is not included in generator timing.
  Source resolution is null for audio streams.
- Source filenames and absolute paths are not serialized. Use non-identifying
  `MAV_BENCH_LABEL` values. Review JSON before sharing publicly.
- Miss versus hit refers to the **application** cache, not the OS page cache.
  OS caching is uncontrolled and can warm between repetitions. No global
  page-cache clearing is performed. Network fixtures and OS cold-cache
  comparisons require a separately documented test environment.
- A failing generation makes the benchmark test fail and does not produce a
  successful report. Do not compare incomplete runs as successful results.
- No hardware acceleration or actual UI frame-present timings are implied.
  CI runners are for compile/smoke checks, not performance baselines.

## Smoke checks

```bash
cargo test --release benchmark_statistics_schema_smoke
cargo test --release benchmark_stream_selection_smoke
cargo test --release benchmark_resource_counters_smoke
```

## Next

C.6.2 expands filmstrip stage timing; C.6.3 expands waveform timing;
C.6.4 covers source barcodes; C.6.5 covers preview/scrub traces, including
screen-size-independent rendering. Record the C.5 commit hash before applying
optimizations, and compare the same media, profiles and hardware.

## Synthetic fixture smoke run (C.6.1a.4)

From the repository root, with Python 3, Cargo and an FFmpeg CLI on PATH:

```bash
python3 scripts/benchmark-fixtures.py /tmp/mavplayer-synthetic-v1
```

On Windows use `python scripts/benchmark-fixtures.py "$env:TEMP/mavplayer-synthetic-v1"`
from PowerShell; on macOS use the same command as Linux. Choose a new output
folder every time. Use `--ffmpeg /path/to/ffmpeg` if needed. The script requires
an FFmpeg CLI with lavfi, testsrc2, sine, MPEG-4 Part 2 and PCM encoding; the
player itself does not gain any CLI or Python dependency.

The fixture is a 12-second 640x360 25 fps MPEG-4 Part 2 video with a one-second
GOP, no B frames, and 48 kHz mono PCM audio (440 Hz sine), in Matroska. Native
encoders are used to avoid external encoder dependencies. Fixture generation
is outside the benchmark processes and timed intervals. The manifest records
recipe, encoder version, byte count and SHA-256. Bitexact flags reduce variation,
but identical bytes across FFmpeg builds or platforms are not guaranteed.

The script runs the existing ignored production benchmark three times in separate
release test processes (decoded filmstrip, compressed filmstrip and waveform), each with one warmup and two
measured repetitions. It checks report schema, automatic stream selection,
metadata, expected sample counts, cache output and run structure; no performance
threshold is imposed. Inherited MAV_BENCH_* variables are cleared to avoid
accidental overrides. Commit and dirty-tree state are recorded when Git is
available. Results and generated fixture remain in the explicitly chosen output
folder. Use `--generate-only` to create the fixture and manifest without Cargo.
Normal tests and CI remain unchanged. This is a functional smoke fixture, not a
representative 4K HEVC performance baseline or a proof of decoded image fidelity.

## Filmstrip quality matrix (C.6.2.1)

```bash
python3 scripts/benchmark-filmstrip.py /path/to/fixture.mp4 /tmp/mav-filmstrip-axes \
  --label local-hevc-4k --matrix axes --runs 5 --warmup 1
```

`baseline` runs Standard/Standard only; `axes` runs nine cases varying one
quality axis at a time; `full` runs all 25 combinations, baseline first.
Each case starts a separate release test process and uses fresh isolated
application caches. The OS page cache is uncontrolled and case order is fixed.
The script clears inherited MAV_BENCH_* settings, records Git provenance,
and accepts optional `--cache-storage`, `--gpu`, and `--fixture-kind` annotations.
The output directory must not exist. Keep raw JSON, logs and summary.csv locally;
logs can contain local paths. Share only reviewed results.

The default decoded benchmark invokes the full decoded-set API, which rejects requests
above its 128 MiB decoded-set budget (including some long/high quality cases).
These are failures of this benchmark path, not proof the adaptive playback or
compressed generation path cannot handle that profile. No quality is silently
reduced. A failed baseline stops the matrix; other failed cases are recorded
and the script returns nonzero after completing the remaining cases. The CSV
summarizes measured runs only; raw JSON remains authoritative. Sample counts
can differ from requested positions due to keyframe deduplication and chapters.
Schema 4 uses strict cache-only APIs for all hits. Stage-level timing is follow-up work. Do not compare these
results with UI latency or use them as a cold-OS-cache baseline.

## Cache representation (C.6.2.2)

Use `--cache-path compressed` in the matrix script, or set
`MAV_BENCH_CACHE_PATH=compressed` for a single filmstrip benchmark. The
default `decoded` preserves the full decoded-set generation path. Compressed
miss invokes the production compressed generator and retains indexed JPEGs;
compressed hit reads the entire indexed JPEG set without decoding its pixels.
Decoded hit invokes the production cache-only decoder. Waveform hit likewise
uses the cache-only reader (without updating cache mtime). Missing or invalid
cache causes a failed run, not fallback generation. A compressed hit validates
the index and reads JPEG bytes, but does not verify each image by decoding it.
Both paths check nonempty output and matching sample counts and cache bytes.
Schema 4 records the path, strict hit policy, requested sample count and
thumbnail dimensions; the actual count remains per run. Requested count is
the regular sampling target, not a count of seeks or decoded frames.

Run each representation in a separate process/output folder. Compressed
results avoid the decoded-set memory cap but still respect the production
compressed cache limits. They do not measure random single-image reads,
GPU uploads or UI latency. Schema 3 hit results are historical and are not
strictly equivalent to schema 4. No generator algorithm or cache format changed.


## Extraction instrumentation (C.6.2.3, schema 5)

Filmstrip miss runs include an `extraction` object; hits and waveform runs
have `null`. Instrumentation is compiled only in test builds and activated
on the benchmark thread, with no production timer overhead. It measures
synchronous FFmpeg API wall times separately: seek, decoder flush, packet
read, decoder send and receive, frame conversion (including scaling/color
conversion), setup and the publication callback (which includes JPEG encoding).
These are API timings, not internal decoder CPU times. Received frames count
successful receive calls, not every frame internally processed by the codec.
Targets include chapter targets; chapter skips, carry-on targets, failed seeks,
rejected frames, timestamp duplicates and conversion failures are distinguished.
The counters describe actual work, not the total number of source keyframes.
The sum of stage times need not equal end-to-end wall time: cache writing,
lookup, loop overhead, cleanup and other operations are not separately timed.
Instrumentation itself adds overhead; compare stage results within schema 5.
JPEG and cache-write instrumentation are separate follow-up work.

For the five frequency profiles at standard resolution use:

```sh
python3 scripts/benchmark-filmstrip.py /path/to/media /tmp/filmstrip-stages \
  --matrix frequency --cache-path compressed --runs 5 --warmup 1
```

The CSV includes medians of extraction counters and timings; raw JSON keeps
all runs. The synthetic smoke runner verifies extraction count invariants.
No sampling policy, cache format, or decoder strategy is changed.

## JPEG and cache instrumentation (C.6.2.4, schema 6)

Every filmstrip miss and hit now reports `cache_metrics`; waveform runs report
null. Successful operations have separate call counts and cumulative wall-clock
milliseconds: `jpeg_encode` (RGBA-to-RGB conversion and encoding), `jpeg_decode`
(including RGBA conversion), `index_read` (index validation), `payload_read`
(seek/read/allocation of JPEG bytes), and `cache_write` (serialization, temporary
file creation, buffered writes, flush and rename). Cache write is not a measure
of physical disk durability; it does not add fsync. File open, key lookup,
locking and other overhead may fall outside these stages. JPEG encoding is
nested within extraction `publish_ms`: do not add both to total elapsed time.
Counters track successful calls only; unsuccessful benchmark runs still fail.
Instrumentation is test-only, synchronous and thread-local. CSV summaries include
separate miss/hit medians; do not sum independently calculated medians as exact
per-run totals. No cache format or sampling changes.

Run the synthetic smoke suite, then compare identical profiles in separate
processes using `benchmark-filmstrip.py --matrix axes --cache-path decoded` and
`--cache-path compressed`, with distinct output directories. For shorter tests,
use `--matrix baseline`. Avoid decoded configurations exceeding its existing
memory limit. OS page-cache state remains uncontrolled.

## Controlled GOP fixtures (C.6.2.5a)

Run from the repository root:

```sh
python3 scripts/benchmark-gop.py /tmp/mavplayer-gop-v1 --runs 3 --warmup 1
```

This wrapper uses the existing schema 6 production benchmark runner. It generates
six 120-second, 640x360, 25 fps MPEG-4 Part 2 fixtures with GOP lengths 1, 12,
25, 50, 125 and 250 frames, without audio, B frames or adaptive scene cuts.
It checks every decoded frame's keyframe flag and rejects unexpected placement
or frame counts before benchmarking. Each fixture has a SHA-256, encoder recipe,
actual keyframe indices and timestamps in `fixture.json`. Encoder output may
vary across versions. GOP changes can also change bitrate, file size and coding
complexity; this is not a pure decoder-latency experiment or a substitute for
real HEVC/H.264 camera footage. Generation and probing occur outside timed runs.

Each GOP directory contains a fixture and a benchmark subdirectory with raw
JSON, logs and CSV. The top-level `summary.csv` combines all profiles and
includes source keyframe counts, sizes and hashes. Use a fresh output directory
for each invocation. Default matrix is all five frequencies at standard
resolution (compressed path). For a quick check use `--gops 1 25 250 --matrix
baseline --runs 2`; `--generate-only` skips Cargo entirely. Python, ffmpeg and
ffprobe CLIs are required for this optional workflow, not for the player.
Do not compare these results as if the OS page cache were cold. No default
sampling changes or CI timing thresholds are introduced.

### Real camera footage (C.6.2.5b)

Run `python3 scripts/benchmark-camera.py INPUT NEW_OUTPUT --label a7iv-xavc-hs --matrix frequency --runs 3 --warmup 1` for each source. Prefer clips longer than 60 seconds for the keyframe extraction path; shorter clips exercise a different strategy. Use original camera files, not transcodes. Label each with the actual recording mode. The script scans video packets outside measured intervals, records stream properties and key-flagged packet PTS statistics, then delegates to the existing V6 matrix. Key packet flags are demuxer indicators, not verified independently decodable frames or a decoded frame census. Scanning may warm OS caches. Sources with multiple non-cover video streams are rejected rather than silently comparing different streams. `--probe-only` skips Cargo. Share JSON and CSV only; inspect labels and logs for private information before sharing. The scan does not extract camera tags, filenames or raw media into the JSON. Compare sources cautiously: content, resolution, bitrate and codec can vary alongside GOP structure.

The first Sony A7 IV and A6500 measurement results, plus a third probe-only A7
candidate, are archived in [2026-12-03-camera](benchmark-results/2026-12-03-camera/README.md).

Duration boundary fixtures for C.6.2.5c are archived in
[2026-12-03-duration](benchmark-results/2026-12-03-duration/README.md). One
sparse-GOP run produced fewer images than requested while the runner reported
success; that timing is explicitly excluded from comparisons.

The first local NVMe versus NAS comparison for C.6.2.5d is archived in
[2026-12-03-local-network](benchmark-results/2026-12-03-local-network/README.md).
NAS and local files had matching SHA-256 hashes. OS page-cache state was not
controlled, so treat this as an initial application-path comparison only.

## Source barcode matrix (C.6.4)

Set `MAV_BENCH_KIND=barcode` and use the same release benchmark command
as above. Example for a shared pass on Linux or macOS:

```sh
MAV_BENCH_MEDIA=/path/to/fixture.mkv MAV_BENCH_KIND=barcode \
MAV_BENCH_BARCODE_MODE=all MAV_BENCH_RUNS=3 MAV_BENCH_WARMUP=1 \
MAV_BENCH_OUTPUT=/tmp/barcode-shared.json \
cargo test --locked --release benchmark_media_cache -- --ignored --nocapture --test-threads=1
```

In PowerShell, set the same variables with `$env:MAV_BENCH_KIND = 'barcode'`
and use a new output file under `$env:TEMP`. Set `MAV_BENCH_BARCODE_MODE` to
`separate` for eight individual generation calls in one measured interval, or
select a single mode: `BarcodeAverage` (default), `BarcodeCompressed`,
`DominantColors`, `Luma`, `LumaRange`, `Saturation`, `VisualComplexity`,
or `FrameDifference`.

Optional `MAV_BENCH_BARCODE_PROFILES` accepts a JSON settings object. For
example, `{"default":{"sampling":"Low","width":"Wide","height":"High"}}`
requests 120 source samples per variant and 3840 output columns. The
`height` setting applies to multirow modes. Use fields such as
`frame_difference` to override a single mode. Set the same profiles on both
sides of a shared versus separate comparison.

The miss calls the production generator on a fresh isolated cache. The hit
loads and validates each requested cache image directly. For barcode reports
`samples` counts output images. The hit's `barcode_sample_counts` lists the
number of distinct sample timestamps stored for each output. Use `barcode_outputs` for the requested
samples and dimensions per variant, and `extraction` for actual targets,
seeks, decoder calls, and frames passed to the analysis callback. The callback
may skip repeated frame timestamps per variant. Its time is included in
`publish_ms`. `barcode_finalize_ms` and `barcode_write_ms` time raster
assembly and cache writing after extraction. RSS is a process high-water mark.

Set `MAV_BENCH_FRAME_SAMPLING=auto` or `on` to benchmark **Sample between
keyframes** for filmstrip or source barcode generation. With `auto`,
extraction counters include both passes when the fallback runs.

The [first source barcode baseline](benchmark-results/2026-12-03-source-barcode/README.md)
includes the eight algorithms, four sampling levels, larger output dimensions,
shared and separate decoding with common and mixed grids, and a 4K comparison.

## Playlist hover cache traces (C.6.5)

Set `MAV_BENCH_MEDIA` to a local fixture (or a mounted network file),
`MAV_BENCH_OUTPUT` to a fresh JSON path and optionally set
`MAV_BENCH_LABEL` and `MAV_BENCH_STREAM`. In PowerShell, set the same
variables through `$env:`. Run:

```sh
cargo test --locked --release benchmark_hover_cache -- --ignored --nocapture --test-threads=1
```

The benchmark seeds an isolated cache with an Ultra filmstrip before timing.
It measures index and payload loading, Standard-to-Ultra compatible lookup,
and random single-JPEG disk reads and decoding. The single-JPEG read time
includes opening and validating the index on each request.

Each 128-position trace starts with an initial window. Sequential, seeded
random and alternating 10%/90% positions then exercise the production window
decoder with 256 MiB, 1 GiB and 2 GiB limits. A synchronous driver applies the
playlist window coverage and full-prefetch rules. The report includes each
target, the selected image time, the action, the number of decoded images and
the retained RGBA pixel bytes. That byte count excludes the JPEG set,
allocator overhead and temporary allocations. Page cache is uncontrolled.

The driver reuses decoded images from the previous window when they come
from the same cache. Set `MAV_BENCH_HOVER_REUSE=false` to benchmark a
baseline that decodes the complete replacement window. Use
`decoded_images` to compare actual JPEG decode counts on the same trace.

These are CPU timings for one active medium. UI worker queues, GPU uploads,
presentation latency, eviction between media, and concurrent generation
require separate measurements.

The [first hover CPU baseline](benchmark-results/2026-12-03-hover/README.md)
compares 59 s and 601 s fixtures at all three budgets.

### Playlist item transitions

Set `MAV_BENCH_MEDIA_LIST` to three distinct video paths separated by
`:` on Linux and macOS or `;` on Windows. Set `MAV_BENCH_OUTPUT` to a
fresh JSON path, then run:

```sh
cargo test --locked --release benchmark_playlist_retention -- --ignored --nocapture --test-threads=1
```

The driver seeds Ultra caches and visits A → B → C three times at each
budget. It calls the playlist's retention, promotion, eviction and preview
publication methods directly. The report counts retained hits, logical JPEG
and index reads, retained decoded pixel bytes and retired image IDs. Logical
reads may be served by the OS page cache. Elapsed time covers CPU processing
through preview selection. On misses, `first_preview_ms` ends at publication
of the initial window. The driver then allows full prefetch to finish before
switching items. Render and worker scheduling require separate measurements.

The retention report also gives active-window and total managed pixel bytes.
See [thumbnail resource accounting](THUMBNAIL-RESOURCE-BUDGET.md) for what
the decoded budget covers.

## Bitrate packet scan (C.B.14)

Build the Linux release CLI and run the benchmark with Python 3, FFprobe
and GNU Time. Pass the FFmpeg stream index and the bin width in milliseconds.
Use `--compare` with a byte-identical copy to alternate between two source
paths, such as a local disk and a mounted share.

```sh
cargo build --locked --release
python3 scripts/benchmark-bitrate.py LOCAL_CLIP NEW_REPORT.json \
  --compare NAS_CLIP --stream 0 --width-ms 250 --runs 6
```

Each path gets one unmeasured warmup pair and six measured pairs by default.
Every pair uses a private configuration and empty application cache. The
first CLI invocation must store a report and the second must hit the cache.
The benchmark checks that reports match across all runs. After timing, it
independently bins FFprobe packets from the primary source and checks each
bin's packet count and payload bytes, plus the total and untimestamped counts.

The report records end-to-end CLI wall time, process peak RSS and the cache
file's logical size. CLI time includes startup and JSON serialization. The
operating system and NAS caches keep their normal behavior. Interactive
playback and cancellation latency require a separate measurement.

See the [first Linux results](benchmark-results/2026-12-09-bitrate/README.md).

### Bitrate cancellation latency

Use a source whose bitrate scan takes longer than 20 ms after the packet loop
begins. The optional comparison path takes a byte-identical copy.

```sh
MAV_BENCH_MEDIA=LOCAL_CLIP \
MAV_BENCH_COMPARE_MEDIA=NAS_CLIP \
MAV_BENCH_OUTPUT=NEW_REPORT.json \
cargo test --locked --release benchmark_bitrate_cancellation -- --ignored --test-threads=1
```

The benchmark runs the same command and cooperative stop flag used by the
bitrate panel. It requests cancellation approximately 1 ms after the
checkpoint before FFmpeg open/probe, or 20 ms after the checkpoint before
the first packet read. It records the actual delay and the time from the
stop request to command return. Each pair of timings runs 12 times per
source, reversing the source order after each round. The stream index
defaults to zero and can be set with `MAV_BENCH_STREAM`.

Cancelled scans must return a cancellation error without producing a cache
entry. A subsequent retry must store a report and a second invocation must
hit it. The measurements use the default worker scheduling and exclude UI
event handling and rendering. OS page-cache and NAS cache state are uncontrolled.

### Multiple bitrate streams

Compare one invocation of `--scan-bitrate-streams 0,1 FILE 1000` with
two invocations of `--scan-bitrate STREAM FILE 1000`, one for each stream.
Use separate, fresh application caches for the two operations so all
requested streams are scanned. Repeat a command against its populated
cache to measure hits. Alternate which operation goes first and record
elapsed wall time for the full operation. Compare the JSON reports after
removing `cache_status`, and verify their packet counts and bytes against FFprobe.

The comparison includes process startup, JSON serialization and any
cache writes. It measures end-to-end CLI performance with the observed
OS and NAS cache states.
