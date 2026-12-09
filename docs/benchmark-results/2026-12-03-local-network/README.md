# C.6.2.5d local NVMe and NAS comparison — 2026-12-03

Two original camera files were benchmarked from local NVMe and from
`/zimaos/media/test/`, an SMB-mounted NAS share. SHA-256 matched for each
local/NAS pair. Each run used `benchmark-camera.py`, the five frequency profiles
at Standard resolution, compressed cache, one warmup, and three measured
miss/hit pairs. The raw JSON and CSV reports are retained under `c0279/` and
`c0011/`; logs and media are excluded.

| Source | Low | Standard | High | Very High | Ultra |
| --- | ---: | ---: | ---: | ---: | ---: |
| C0279 local miss | 9.437 s | 19.926 s | 39.707 s | 42.261 s | 55.916 s |
| C0279 NAS miss | 7.115 s | 14.309 s | 28.372 s | 42.162 s | 55.785 s |
| C0011 local miss | 4.566 s | 9.302 s | 17.953 s | 26.954 s | 35.668 s |
| C0011 NAS miss | 4.553 s | 9.228 s | 17.971 s | 26.906 s | 35.574 s |

The NAS/local miss-time differences were -24.6%, -28.2%, -28.5%, -0.2%, -0.2%
for C0279 and -0.3%, -0.8%, +0.1%, -0.2%, -0.3% for C0011. These results do
not establish that NAS is faster. C0279's unusually large difference is
consistent with uncontrolled cache/order effects or run variability; its
measured send/decode stage dominates total time, so source storage is only one
part of the path. C0011's local and NAS miss times are nearly identical.

The scan and fixed profile order warm the OS page cache. Application-cache
miss means regeneration, not an OS cold read. The benchmark does not clear
system caches and provides no independent measure of storage throughput or
network latency. NAS hits were also much lower than local hits in this pass,
which likely reflects sub-millisecond timing variability and must not be read
as a network advantage. The test only supports the limited observation that
these cached NAS sources did not create an obvious miss-time penalty on this
host. It is not a controlled NVMe-vs-network storage benchmark.

To isolate source I/O, follow up with repeated alternating local/NAS runs, a
large sequential read throughput test, and a separately documented cold/warm
OS-cache method that does not flush global caches. Include a network copy of
the C0381 A7 sample if camera-content comparisons are useful.

An alternating Standard-only C0279 pass was then run in this order:
local, NAS, NAS, local, local, NAS. Each invocation used one warmup and three
measured repetitions. Local invocation medians were 14.329, 14.235 and 14.268
seconds (group median 14.268 s); NAS medians were 14.284, 14.260 and 14.265
seconds (group median 14.265 s). Their difference is 0.003 s. This supports
the practical conclusion that the 2.5 GbE/NAS path is not a measurable
bottleneck for this workload on this setup. Raw alternating reports are in
`c0279/alternating-standard/`.
