# C.7 thumbnail resource accounting

The decoded thumbnail preference is 256 MiB by default and ranges from
64 MiB to 8 GiB. Each player UI applies this target to its own decoded
previews. The playlist gets the configured target minus the timeline's
currently reported decoded pixels.

| Allocation | Current accounting |
| --- | --- |
| Timeline previews | Full decoded samples and adaptive hover, filmstrip and chapter surfaces count toward the amount subtracted from the playlist target. Adaptive hover also has a 16-image retention limit. |
| Playlist full sets and active hover | The active window is charged first. The playlist evicts older full sets in recency order to fit the remainder. A small active window can stay available when it alone exceeds the remaining budget. |
| Representative previews | The playlist has a separate entry-count limit. These previews are outside the decoded set budget. |
| Compressed JPEGs | The thumbnail cache has a per-set payload limit of 80 MiB. A live compressed set has its own RAM cost. |
| Waveform and barcode | Waveform peaks and barcode image buffers are outside this thumbnail target. Frame Difference also retains a source frame during generation. |
| Worker and render allocations | Temporary decoder and conversion buffers, worker handoff, GPU textures and decoder surfaces are outside this target. |

Moving a complete active hover window to a retained set transfers its
preview vector. Overlapping windows reuse the same image objects. The
published set accounts for those objects once. During handoff, a worker and
the current window can share a reference to the same image.

The decoded RAM preference shows the current window's timeline and playlist
pixel totals in IEC units. When prefetch is in progress, it shows the
additional reserved bytes. The reservation omits pixels already present
in the active preview so it can be added to the decoded totals.

Before full hover prefetch starts, the playlist reserves the pixel size of
the requested decoded set and trims older retained sets. The reservation
includes the overlapping active window because those pixels are reused.
The worker starts after the reservation has been applied. Completion
replaces the reservation with the actual preview set. Cancellation and
worker failure clear the reservation. A cancelled worker can briefly retain
its in-flight buffers until it reaches its next cancellation check.

Playlist generation normally publishes a compressed cache and returns one
representative image. If saving fails, the worker checks the latest unused
allowance before decoding a fallback set and after each JPEG. The allowance
reserves space for the timeline, active hover window and retained playlist
sets. If the set no longer fits, the worker releases any partial decode
and reports the failed publication and fallback. The UI checks its current
limit again when receiving a complete set. At that point an oversized result
keeps only the nearest representative image. A JPEG already being decoded
can finish before a budget reduction takes effect.

Playlist generation reaches the task pause checkpoint around cache
decoding and before publishing a completed result to the UI. A paused
fallback retains the partially decoded pixels until it resumes or is
cancelled. On resume, it checks the current budget before the next JPEG.
Cancellation releases the partial set. The cache write lock is released
before the decoder can wait at a pause checkpoint.

Source barcode generation runs on a dedicated worker with reduced
scheduling priority. The queue waits while playback opens a file.
Linux and Windows use their existing worker priority settings. macOS
sets the calling worker to Darwin background priority. Preview, pause
and cancellation controls still run through the existing task queue.
The priority calls are best effort. A process-wide concurrency limit
and contention measurements during playback are separate work.

The [playlist retention trace](benchmark-results/2026-12-03-hover/playlist-retention-managed-budget.json)
reports active-window and retained pixels at each transition. Across the
three budgets, observed peaks were 7.91 MiB at 256 MiB, 843.75 MiB at
1 GiB and 1265.63 MiB at 2 GiB. A separate regression test forces an
active window to displace an older set and then lowers the budget below
the active window size.

The target applies to managed preview pixels. Process RSS and GPU
allocations require separate observations. Per-process coordination across
windows, worker allocation limits and managed texture accounting are
still open.
