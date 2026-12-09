# C.B.1 packet analysis

The `analysis.packets.scan` application command accepts a regular media file
and an explicit, zero-based FFmpeg stream index. It supports audio and video
streams and excludes cover art. The executable exposes the command as:

```sh
mavplayer --scan-packets 0 "path/to/clip.mp4"
```

The command works without opening a player window. It prints a JSON report
and uses the linked FFmpeg libraries. Source opening restricts FFmpeg to
the file protocol, which covers local files and mounted shares. The reader
uses the existing FFmpeg format probe and then walks packets without running
a frame decoder. It keeps counters and timestamp bounds in memory.

The report stores the container stream ID separately from the stream index.
The time base is a pair of integers. Multiply a tick by the numerator and
divide by the denominator to obtain seconds. Stream timestamps stay in the
original time base, including negative values. Container start is reported
separately in microseconds. The selected timestamp uses PTS when present
and DTS as fallback. Missing timestamps and durations are counted explicitly.

Backward PTS and DTS steps are counted separately in packet order. The
largest forward DTS gap uses adjacent packets with a known preceding decode
end. This measures a gap in timestamps and leaves the interpretation to later
analysis. Known packet durations are reported as a minimum and maximum.

Payload bytes are packet sizes from the selected stream. Container overhead
is outside that count. Key flags reflect the demuxer's packet flags. A key
flag alone cannot establish independently decodable frames. The scan can
check for cancellation between calls to FFmpeg.

## C.B.2 time bins

```sh
mavplayer --scan-bitrate 0 "path/to/clip.mp4"
mavplayer --scan-bitrate 0 "path/to/clip.mp4" 250
```

The optional interval is an integer from 1 to 60,000 milliseconds. The
default is 1000 ms. The origin is the container start when available,
then the stream start, then zero. The report names the chosen origin.
A bin at index `i` represents `[i × width, (i + 1) × width)` relative to
that origin. The scanner uses integer time-base arithmetic, including
for timestamps before the origin.

All payload bytes from a packet go into the bin containing its PTS, or its
DTS when PTS is unavailable. The scanner does not spread bytes over the
packet duration. The bin rate is payload bytes × 8 divided by nominal bin
duration. First and last bins use that same duration. A missing bin inside
the reported range had no timestamped packet start. Unplaced bytes remain
visible in the packet report.

Reports are sparse and sorted. At most 100,000 bin positions may lie between
the first and last occupied bin, inclusive. Choose a wider interval if the
source exceeds that range. The packet report accompanies the bins and provides
the totals for placed and unplaced bytes.

### Multiple streams in one pass

```sh
mavplayer --scan-bitrate-streams 0,1 "path/to/clip.mp4" 250
```

Use distinct FFmpeg indices for audio and non-cover video streams. The
command prints a JSON array in the requested order. Each entry uses
the same packet counts, bins and statistics as
the single-stream command. The array gives separate payload rates for each
stream. The default interval is 1000 ms.

### Persistent results

The bitrate report uses a versioned cache in the configured thumbnail and
waveform cache directory. Its identity includes the resolved source path,
file size, modification time, stream index, interval width, analysis
revision and linked libavformat version. A cache entry includes a checksum.
Source changes detected during the scan prevent publication.

The JSON field `cache_status` reports `hit` for reuse, `stored` after
publishing a refreshed result, or `uncached` when the cache is unavailable.
An invalid entry triggers a rescan. The existing cache size, retention and
clear controls include these files. The source stamp detects ordinary
file changes. A replacement that preserves both file size and modification
time may need a cache clear. The bitrate reports store binned totals.
The keyframe command has a separate cache entry per video stream.

Single-stream and batch bitrate commands share entries. Each batch result
reports its own `cache_status`. A batch loads any valid entries first
and computes all missing reports in one demux pass. A fully cached batch
returns without opening the source in FFmpeg.

On Linux, C0279 at 250 ms returned `stored` on the first scan and `hit` on
the second with identical report data. Its 1000 ms report used a separate
entry.

On Linux, independently binning the Sony C0279 packet list from FFprobe
matched the command's packet counts and payload bytes in every bin. The
video stream had 1,310,338,885 payload bytes across 75 bins at 1000 ms
and 300 bins at 250 ms. The audio stream had 14,376,960 bytes across
75 bins at 1000 ms. Both streams placed all their bytes on the timeline.

## C.B.3 statistics

The bitrate command includes a `statistics` object computed from the report
on both a fresh scan and a cache hit. The result gives the mean, minimum,
median, maximum, 95th and 99th percentiles, population standard deviation,
and peak-to-mean ratio. Rates use bits per second. Percentiles use nearest
rank and the median averages the middle two rates for an even sample count.

Every full nominal interval between the first and last occupied bin counts
toward the distribution. Gaps contribute zero and the edge intervals use the
same nominal width. No time outside that range is added. Bytes without a
timestamp count toward `total_encoded_bytes` and appear separately as
`unplaced_bytes`. Those bytes have no interval rate. If the stream has no
timestamped packets, the statistics field is null.

## C.B.4 Bitrate Analysis panel

Open **Bitrate Analysis** from the menu, or use **Ctrl+Shift+I** on
Windows and Linux or **Cmd+Shift+I** on macOS. The panel analyzes the
playing local file. It starts with the selected video stream where one
exists and otherwise uses the selected audio stream.

| Key | Action |
| --- | --- |
| Up / Down | Previous or next audio/video stream |
| T | Switch between single-stream and combined bitrate |
| G | Cycle through Bitrate, Histogram and Cumulative |
| S | Cycle through the scales on the Bitrate chart |
| Space | Add or remove the current stream in Combined view |
| Left / Right | Move the cursor by one second |
| Enter | Seek to the cursor |
| I / O (or [ / ]) | Set the In or Out point at the cursor |
| Backspace | Clear the range |
| E / Shift+E | Export CSV / JSON |
| + / − | Zoom around the cursor |
| R | Refresh the report |
| Esc | Close the panel |

Click the graph to seek. Drag across it to set a range. The orange line
tracks the playhead and the other vertical line marks the cursor.
The graph shows 1 s source intervals and
preserves the highest bitrate when several intervals share a display
column. The interval count, empty intervals, minimum, median, mean,
p95 and peak describe the whole selected stream.

On files with multiple eligible streams, select **Combined** to plot their
total payload bitrate. The tracks selected for playback are included
initially. The stream dropdown shows an audio or video icon on each row.
In **Single stream**, choose an item to analyze that stream. In **Combined**,
choose an item to toggle whether it is included. The list below the picker
identifies included streams by FFmpeg index. Up/Down browses the streams
and Space toggles the focused stream in Combined view.

The panel dispatches the same commands as the CLI on a background worker.
Single-stream reports use the shared cache. Combined can sum cached reports
when every selected stream has a current entry at the requested width and
its bins use the common container time axis. If an entry is missing or its
origin is incompatible, the panel runs one aggregate scan. **Refresh**
runs a fresh scan in Combined. Changing the requested analysis or closing
the panel requests cancellation of the previous job.

### C.B.5 Chart views

Select **Bitrate**, **Histogram** or **Cumulative** above the graph, or
press **G**. The histogram groups intervals into 16 equal bitrate bands
from zero to the highest rate in scope. Bar height represents time spent
in each band. Empty intervals contribute to the zero-rate band. An
all-zero selection is shown as one band.

The cumulative view uses the time axis and adds encoded packet bytes
at the end of each interval. The line stays flat through empty intervals.
With a marked range, the sum starts at zero at its first boundary. The
scale shows the total timestamped payload for the whole report or that
range. Both views use the existing analysis, and refresh after releasing
a dragged range.

Click or drag on **Bitrate** or **Cumulative** to seek or mark time.
The histogram's horizontal axis is bitrate.

### C.B.7 Bitrate scales

Open **Scale** on the Bitrate chart, or press **S** to cycle between
**Absolute**, **Relative**, and **Logarithmic**.

- **Absolute** is linear from zero to the report peak by default.
  Choose **Absolute ceiling** to use a fixed preset from 64 kb/s to
  2000 Mb/s. Equal rates occupy equal heights when the ceiling matches.
- **Relative** sets 100% to the report's P95, with the peak as the
  reference when P95 is zero.
- **Logarithmic** uses the full report peak as the top of the scale.
  It compresses high rates and expands low rates. Zero stays at the
  bottom, and the middle guide is labeled with its corresponding rate.

An accent mark at the top identifies displayed columns above the ceiling.
The scale references use the full report across zoom and range changes.
The controls change the plot only. Statistics and exported values are in
physical units.

### C.B.10 Time range

Position the cursor and mark **In** and **Out** with the buttons, **I** and
**O**, or the bracket keys. You can also press the graph and drag in either
direction. **In** stays where you pressed, and **Out** follows the pointer.
On release, the graph highlights the analyzed span and updates the statistics
from the existing bins. The panel snaps the earlier
mark down and the later mark up to the nearest 1 s bin boundaries. The
reported range includes its start and excludes its end. Selected bins
without packets contribute zero, including time before a delayed track begins.

**Est. stream-copy payload** sums encoded packet bytes whose timestamps
fall in the highlighted bins. It excludes untimestamped bytes and container
overhead. The output size of an actual remux can also depend on keyframe
alignment and packet handling at the cut. Use **Clear range** or
**Backspace** to return to whole-report statistics.

### C.B.12 Export

Use **Export CSV** or **Export JSON** under the graph. The export captures
the current stream selection and range when you open the save dialog.
With a completed range it exports the highlighted bins. With fewer than
two marks it exports the whole report. Clear or fix an invalid range
before exporting.

Both formats give one row or object per interval, with start and end in
seconds, packet count, payload bytes and bits per second. Empty intervals
have zero values. CSV repeats the mode, scope, stream indices separated
by `|`, and bin width on each row. JSON also includes the source filename,
bin origin, timestamp policy, selected time bounds and statistics.

## C.B.6 bitrate on the timeline

Choose **Bitrate** in the timeline visualization menu or press
**Ctrl+Alt+I** on Windows and Linux or **Cmd+Option+I** on macOS.
The strip uses the playing video stream, or the playing audio stream
when no video stream is selected. It reads a saved 1 s analysis on a
background thread. Playback keeps the classic seekbar when the report
is missing. Open **Bitrate Analysis** for the relevant stream to
prepare the report. When that scan finishes, the current timeline can
pick up the new result.

Brighter sections represent higher bitrate relative to the peak of that
strip. In timeline settings, enable **Use bitrate bars** to show the
same data as separate columns. In either style, each display column
preserves the highest source bin it covers. Switch styles with
**Ctrl+Alt+Shift+I** on Windows and Linux or **Cmd+Option+Shift+I**
on macOS.

Enable **Overlay audio bitrate** to draw the selected audio stream as
dashes on the same plot. Their height is relative to that audio
stream's own peak. The overlay is off by default and appears when the
selected audio stream has saved 1 s analysis. If the file plays audio
alone, that stream remains the primary display. Toggle the overlay with
**Ctrl+Alt+Shift+A** on Windows and Linux or **Cmd+Option+Shift+A** on macOS.

The timeline readers only open cache records and check source identity.

### Automatic video bitrate on playback

Enable **Analyze video bitrate on playback** under **Preferences → Thumbnails**,
in **Timeline Settings**, or under **View → Timeline bitrate**.
The option is off by default. When enabled, opening a seekable local video
prepares 1 s bitrate data for the selected video stream if its cached report
is missing. You can pause or cancel the scan in **Background Tasks**.
Disabling the option cancels the automatic scan and retains saved reports.
Manual analysis remains available for video and audio streams.

### Bitrate while scrubbing playlist items

Turn on **Playlist → Bitrate while scrubbing** or press **Ctrl+Alt+B**
on Windows and Linux or **Cmd+Option+B** on macOS. The setting is off
by default and is available in **Playlist Panel Settings** and Playlist
preferences.

Move the pointer across a local file's row to see its bitrate at that
position. Video and audio use separate graphs, each scaled to its own
peak. The marker and time label follow the pointer, and the numeric rate
comes from the corresponding 1 s bin. Empty bins between occupied bins
show zero. Positions outside a stream's reported range show a dash.
The graphs can appear alongside a thumbnail or waveform preview, or
on their own.

The preview loads saved 1 s reports for the playlist item's video and
audio streams off the UI thread. It shows each available report as it
finds it in the cache. To prepare both streams, select them in **Bitrate
Analysis** or run `--scan-bitrate` for each corresponding stream index.

Waveform generation already reads the compressed packets of the
selected audio stream before passing them to its decoder. A future joint
request can accumulate audio bitrate at that point and publish both
reports from one demux pass.

Thumbnail extraction seeks between sample positions. It can skip packets
and read some packets more than once. A combined video bitrate and thumbnail
job would need to read packets sequentially, count them before decoding,
and decode the frames needed by the thumbnail sampler.

## C.B.8 Combined bitrate

```sh
mavplayer --scan-bitrate-total 0,1 "path/to/clip.mp4" 250
```

The command reports the sum of the selected audio and non-cover video
packet payloads. It keeps the selected stream indices in its JSON output.
File size can also include unselected streams and container data such as
muxing overhead, which are outside this measurement.

Packets use PTS with DTS as fallback and are aligned using each stream's
exact time base. All streams share the container start as the bin origin
when it is available, or time zero otherwise. The result preserves any
offset between streams and includes negative bin indices when needed.
The usual 1000 ms default, bin limits and statistics apply. Packets with
neither timestamp appear in the total and untimestamped counts.

The command reads the source in one demux pass and computes a fresh
aggregate on that shared time axis.

On Linux, FFprobe's packet list independently matched all 300 bins of
the [C0279 video and audio report](benchmark-results/2026-12-09-bitrate/c0279-total-250ms.json)
at 250 ms. The two streams contributed 5460 packets and 1,324,715,845 bytes.
A synthetic MP4 with offset audio and a raw H.264 stream without
timestamps also matched the independent calculation.

## C.B.9 Keyframe packet index

```sh
mavplayer --scan-keyframes 0 "path/to/clip.mp4"
```

The stream argument is the absolute FFmpeg stream index. This command
accepts non-cover video and prints a JSON report. It reuses the packet reader
without opening a frame decoder. The index lists packets with FFmpeg's key
flag in demux order and preserves both PTS and DTS in stream time-base ticks.
It also records the corrupt flag and counts key packets without a timestamp.

For the gap statistics the command uses PTS when present and DTS as
fallback, sorts the retained timestamps, and collapses duplicates before
measuring adjacent gaps. The report gives the count, minimum, maximum, mean
and median in stream ticks. It leaves out the intervals before the first
key packet and after the last. Zero or one distinct timestamp yields no gap
statistics. The index retains up to 100,000 timestamped key packets in
demux order. `omitted_key_packets` reports the number beyond that limit,
and gaps describe the retained entries.

The packet flags provide candidate keyframe positions. Open GOP and
codec-specific random-access behavior require validation before the index
can drive seeking or determine actual GOP length in frames.

The cache uses one entry per source revision and video stream, independent
of the bitrate interval. `cache_status` reports `stored`, `hit`, or
`uncached`. It uses the configured thumbnail and waveform cache directory
and participates in its existing size, retention and clear controls.

The thumbnail and source barcode generators use a saved index during
**Sample between keyframes → On** and the precise retry of **Auto**.
For a target between an upcoming key packet's DTS and PTS, they try starting
from the previous key packet's PTS and decode forward to the target. Missing,
incomplete or ambiguous indexes leave the normal seek available. An earlier
seek that produces no sample retries at the original seek time. Run
`--scan-keyframes` before regenerating previews to enable the hints for that
stream. The seek hint does not certify the underlying codec entry point.

Exact playback seeks on local video files use the same hints for the
selected stream. When a hint applies, the demuxer first tries a backward
seek in the video's time base and the decoders retain the original
presentation target. If that seek fails, the demuxer uses its usual seek
request. The playback session reads hints on the first exact seek and
reloads them if the video stream or cache directory changes. Reopen the
file to use indexes saved after its first exact seek. Playback does not
scan the media to build an index on demand.

### Frame stepping

The default shortcuts are comma for **Previous Frame** and period for
**Next Frame**. For a seekable local video, Previous Frame pauses playback
and decodes from before the displayed position. The presenter selects the
last real picture before the current picture's timestamp and leaves the
current picture queued for a forward step. When the initial seek lands too
late, the player tries an earlier start. A step past either end keeps the
current picture. On resume, the audio and video realign from the displayed
frame position.

### Random-access audit

The opt-in release test compares a continuous software decode with fresh
backward seeks on the same stream. Set an unused output path for the JSON
report. The stream index defaults to zero.

```sh
MAV_KEYFRAME_AUDIT_MEDIA=/path/to/clip.mp4 \
MAV_KEYFRAME_AUDIT_STREAM=0 \
MAV_KEYFRAME_AUDIT_OUTPUT=/tmp/keyframe-audit.json \
cargo test --locked --release audit_keyframe_random_access -- --ignored --test-threads=1
```

The test probes up to twelve candidates spread across the retained index. It
selects key packets with PTS, excludes corrupt flags and avoids ambiguous
packet identifiers. Each probe records the earliest video packet after the
seek. It checks the byte offset when available, since a demuxer can omit or
change DTS after a seek. If it can identify the candidate, it compares the
first twelve reference frames at or after the key packet PTS, plus any
earlier presentation timestamps on packets read during that probe. Frame fingerprints cover the
software decoder's pixel format, dimensions and active pixel bytes. The JSON
keeps different seek landings and decoder errors visible. A clean comparison
describes the tested seek and frame window.
For missing leading pictures, `thumbnail_checks` records the timestamps
returned by the production sampler with and without a cached index.
`playback_checks` records the timestamps and pixel matches of the frames
actually presented by a paused player after absolute and relative seeks.
`frame_steps` checks the displayed timestamps, pixels and paused position
when stepping in both directions, including at both ends and after a seek.
On Linux, 259 checks matched across six H.264 and HEVC fixtures with the
keyframe cache empty for frame stepping. The VFR fixture used a 60 fps source
and kept frames 0, 1, 2 and 7 from each ten-frame group. Its last displayed
timestamp extended past the container's reported duration. The paused
position followed the displayed picture through the final frame.

On Linux with libavformat and libavcodec 63.1.102, all 42 seeks across six
fixtures landed on the intended packet and matched all 504 reference frames
at or after its PTS. The two closed-GOP MP4 fixtures had no leading pictures
in the probes. In each open-GOP MP4 and MKV fixture, the six seeks after the
initial key packet omitted three leading pictures each. Both MKV files
reported no DTS on those first packets after seeking, while their PTS and
byte offsets matched the continuous read.

The thumbnail sampler selected all 36 requested leading frames across the
two open-GOP MP4 fixtures with the saved index. The ordinary seek selected
zero of those exact frames. In the two MKV remuxes each path selected all
36 requested leading frames. The check compares selected timestamps against
the continuous decode on these fixtures.

The paused player matched both timestamps and pixels on the same 36 MP4
frames with the index. It selected a later frame for each of those targets
with its ordinary seek. Both playback paths matched all 36 frames in the
MKV remuxes. An H.264 MP4 remux with a two-second source start offset also
matched all 18 requested leading frames using the index.
The result held for all 18 targets on stream 1 in a two-video MP4, both
when that stream was selected by default and after switching to it.
FFmpeg emitted H.264 reference-picture warnings during the audit.

The fixtures used seven seconds of `testsrc2=size=192x108:rate=24` and
`yuv420p`. The libx264 and libx265 parameters were
`keyint=24:min-keyint=24:scenecut=0:bframes=3:b-adapt=0:open-gop=0` or
`open-gop=1`. The open MP4 files were also remuxed to MKV with stream copy.
`trace_headers` confirmed non-IDR recovery points in the open H.264 file and
CRA and RASL units in the open HEVC file.

A seek to a key packet's PTS can match the continuous decode from that
point while losing pictures presented just before it. Frame-accurate
seek selection needs to account for those leading pictures when choosing
where to start decoding.
