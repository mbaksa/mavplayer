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

- Schema version 3 produces JSON with raw per-run timings and cache bytes,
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

The script runs the existing ignored production benchmark twice in separate
release test processes (filmstrip and waveform), each with one warmup and two
measured repetitions. It checks report schema, automatic stream selection,
metadata, expected sample counts, cache output and run structure; no performance
threshold is imposed. Inherited MAV_BENCH_* variables are cleared to avoid
accidental overrides. Commit and dirty-tree state are recorded when Git is
available. Results and generated fixture remain in the explicitly chosen output
folder. Use `--generate-only` to create the fixture and manifest without Cargo.
Normal tests and CI remain unchanged. This is a functional smoke fixture, not a
representative 4K HEVC performance baseline or a proof of decoded image fidelity.
