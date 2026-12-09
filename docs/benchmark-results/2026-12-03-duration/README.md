# C.6.2.5c duration boundary measurements — 2026-12-03

Synthetic `testsrc2` fixtures used MPEG-4 Part 2, one encoder thread, no B
frames or audio, fixed quality, and GOP 12 or 250. Each duration boundary was
probed just below and above the existing bucket edge: 59/61 s, 599/601 s, and
3599/3601 s. The first two sets used 640×360 at 25 fps; the one-hour set used
320×180 at 5 fps to keep the encoded fixtures and extraction work bounded.
Each benchmark used Standard frequency, standard thumbnail resolution,
compressed cache, one warmup, and two measured runs. Raw reports are preserved
in the adjacent directories. Fixture generation and probing were outside the
timed benchmark.

| Duration | GOP | Requested | Produced | Miss median |
| ---: | ---: | ---: | ---: | ---: |
| 59 s | 12 | 20 | 20 | 19.89 ms |
| 59 s | 250 | 20 | 20 | 131.53 ms |
| 61 s | 12 | 60 | 60 | 49.00 ms |
| 61 s | 250 | 60 | 7 | 22.50 ms* |
| 599 s | 12 | 60 | 60 | 49.35 ms |
| 599 s | 250 | 60 | 60 | 49.26 ms |
| 601 s | 12 | 120 | 120 | 97.24 ms |
| 601 s | 250 | 120 | 60 | 65.31 ms |
| 3599 s | 12 | 120 | 120 | 76.21 ms |
| 3599 s | 250 | 120 | 120 | 50.25 ms |
| 3601 s | 12 | 240 | 240 | 148.26 ms |
| 3601 s | 250 | 240 | 240 | 61.37 ms |

*The 61 s/GOP 250 row is an invalid success from the matrix runner: only 7 of
60 requested thumbnails were published, despite no reported seek failure. It
must be excluded from timing comparisons. The runner validates that miss and
hit agree, but it does not require the result count to match the requested
count. This is a validation gap, not evidence that the sparse GOP is faster.

The production duration policy changes counts discontinuously at each boundary:
20→60 at 60 seconds, 60→120 at 600 seconds, and 120→240 at 3600 seconds.
With GOP 12, miss time approximately scales with the requested count in these
fixtures. Sparse GOP results vary: the 601 s fixture produced only half the
requested thumbnails, while both one-hour cases completed the requested set.
This shows that request count, output count, and seek/decode work must be
reported separately. Sparse GOP handling depends on the extractor's precise
versus keyframe path and can change just across the 60-second threshold.

Do not derive a continuous duration formula from these data alone. The fixture
frame rate and resolution differ for the one-hour set, only two measured runs
were collected, and there is no VFR fixture or real camera duration series.
The synthetic pattern has fixed visual complexity and does not model varied
camera motion or codec profiles. A suitable next step is fixing benchmark
validation to reject unexpected output counts, then adding VFR and longer real
media coverage before revising user-visible sampling defaults. Any future
formula must preserve frequency profiles and avoid capping precise extraction
at the number of keyframes.

## Timestamp coverage follow-up

The opt-in benchmark report now records `requested_target_times_seconds` and,
for each filmstrip miss, `sample_times_seconds`. A repeated 61 s/GOP 250 run
confirmed seven actual timestamps (0, 10, 20, 30, 40, 50 and 60 s) for 60
requested midpoint targets. Only 12 of 60 requested targets had an actual
thumbnail within one second; median nearest-thumbnail distance was 2.458 s
and maximum distance was 4.925 s. All three miss runs agreed. This quantifies
temporal coverage for that synthetic fixture, but does not judge visual
representativeness; that requires inspecting the images or an image-content
metric tied to explicit quality criteria. The raw report is in
`../../../../tmp` only in the working environment, so archive it separately if
these exact run values need to be retained outside the local temp directory.
