# C.6.2.5b camera footage results — 2026-12-03

Two original Sony camera files were measured with `scripts/benchmark-camera.py`
using the five frequency profiles at Standard thumbnail resolution, compressed
cache path, one warmup and three measured miss/hit pairs per profile. A third
file was probed only. All 10 measured profiles completed successfully. The
archived JSON and CSV files are the raw evidence; media and logs are excluded.

| Source | User identification / shooting conditions | Duration | Video | Video bitrate | Key-flagged packets / video packets | Median key-flag gap |
| --- | --- | ---: | --- | ---: | ---: | ---: |
| C0279 | A7 IV, S-Log3, moving gimbal | 74.88 s | H.264 High 4:2:2, 3840×2160, 25 fps, 10-bit 4:2:2 | 140.0 Mb/s | 156 / 1872 | 0.48 s |
| C0011 | A6500, stationary tripod | 175.20 s | H.264 High, 3840×2160, 25 fps, 8-bit 4:2:0 | 53.5 Mb/s | 365 / 4380 | 0.48 s |
| C0381 | User believes A7; probe only | 119.52 s | H.264 High 4:2:2, 3840×2160, 25 fps, 10-bit 4:2:2 | 140.0 Mb/s | 249 / 2988 | 0.48 s |

Recording mode (XAVC S/HS/S-I) was not independently verified. S-Log3 and
camera identification above come from the user; codec, format and rates come
from ffprobe. Key packet flags are demuxer indications, not a decoded keyframe
census or proof of independently decodable frames.

| Source | Frequency | Requested / produced | Miss median | Hit median | Sent packets / target | Duplicate frames |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| C0279 | Low | 30 / 30 | 9.437 s | 0.163 ms | 13 | 0 |
| C0279 | Standard | 60 / 60 | 19.926 s | 0.323 ms | 13 | 0 |
| C0279 | High | 120 / 78 | 39.707 s | 0.282 ms | 13 | 42 |
| C0279 | Very High | 180 / 78 | 42.261 s | 0.249 ms | 13 | 102 |
| C0279 | Ultra | 240 / 78 | 55.916 s | 0.386 ms | 13 | 162 |
| C0011 | Low | 30 / 30 | 4.566 s | 0.205 ms | 13 | 0 |
| C0011 | Standard | 60 / 60 | 9.302 s | 0.256 ms | 13 | 0 |
| C0011 | High | 120 / 120 | 17.953 s | 0.357 ms | 13 | 0 |
| C0011 | Very High | 180 / 180 | 26.954 s | 0.467 ms | 13 | 0 |
| C0011 | Ultra | 240 / 183 | 35.668 s | 0.494 ms | 13 | 57 |

All measured profiles reported zero seek failures. Median per-run decoder
`send_ms / elapsed_ms` was about 95–98% across the matrix. This is wall time
inside synchronous FFmpeg send calls, not isolated decoder CPU time. JPEG
encoding and cache writing were small by comparison. For C0279, increasing
the requested count from 120 to 240 kept 78 produced thumbnails while the
median sent-packet count rose from 1560 to 3120. C0011 reached 183 produced
thumbnails at Ultra despite 365 key-flagged packets. The existing extraction
strategy is keyframe-aware and deduplicates output, but it still performs work
for repeated targets; a reusable, verified keyframe index is a candidate for
C.6.2.6. These results do not establish the maximum number of independently
decodable or precisely selectable frames.

The two files differ in duration, codec profile, bit depth, chroma sampling,
bitrate, image content and camera motion. Their times cannot isolate any one
of those factors. The packet scan and fixed case order can warm the OS page
cache; the figures are application cache miss/hit timings, not cold-disk or UI
latencies. With three measured runs, p95 is unavailable. FFmpeg logged MP4
edit-list/index warnings during C0279 decoding even though all profiles
completed; inspect these before interpreting seek accuracy. No quality profile
or sampling policy was changed.

Provenance: Linux x86_64, Intel Core Ultra 7 265K, linked FFmpeg 9.0.2,
release benchmark schema 6, commit `4d9163812bcfa875ab3000796bd619219e7cef05`,
working tree dirty due to existing benchmark development. SHA-256 source
identities (no media is included):

- C0279: `8acff67850af77cd86083183ea978b940158276589b5e963ffdab5810209cd8a`
- C0011: `0120548b4ed37d5b44aa1ab841977b7da517b2da75cc609905eed0716a0661e6`
- C0381: `86d86d000a98a29f9d1cbe4e45b77b241c569180f12922225817595b146ecb7e`

Next: C.6.2.5c should test duration scaling with controlled content and
codec settings. C.6.2.6 should validate the duplicate-target hypothesis and
measure any optimization against the same source files, including actual
thumbnail fidelity and exact frame selection where required.
