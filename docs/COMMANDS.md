# Application command foundation

MavPlayer currently has three entry points for interactive input. GPUI
actions route keyboard bindings and the native macOS menu. The in-window
menu also uses callbacks. The shortcut registry owns labels and binding
overrides, including focus restrictions. Collection storage, playback and
background work already have different owners, so command adapters call
those owners rather than moving the operations into input handlers.

The initial command context takes an explicit configuration root. A typed
command supplies its arguments and returns a typed result. Dispatch adds the
stable command ID to failures while preserving the original error. The
collection library still validates names and owns indexing and publication
under its existing locks.

| Command ID | Inputs with an explicit workspace | Output | Entry points |
| --- | --- | --- | --- |
| `collections.create` | Collection name | Created collection ID | Collection creation dialog and `--create-collection` |
| `collections.list` | None | Ordered collection IDs, names and default flags | `--list-collections` |
| `analysis.packets.scan` | Local file path and stream index | Packet totals and timestamp diagnostics | `--scan-packets STREAM FILE` |
| `analysis.bitrate.generate` | Local file path, stream index and interval in milliseconds | Timestamped payload bins and packet totals | `--scan-bitrate STREAM FILE [BIN_MS]` |
| `analysis.bitrate.scan_streams` | Local file path, comma-separated stream indices and interval in milliseconds | Cached per-stream reports with one demux pass for misses | `--scan-bitrate-streams STREAMS FILE [BIN_MS]` |
| `analysis.bitrate.scan_total` | Local file path, comma-separated stream indices and interval in milliseconds | Combined payload bins and statistics on a common time axis | `--scan-bitrate-total STREAMS FILE [BIN_MS]` |
| `analysis.bitrate.export` | Report, optional selected range, format and destination path | CSV or JSON file | Bitrate Analysis panel |
| `analysis.keyframes.scan` | Local file path and video stream index | Cached key-flagged packet timestamps and gap statistics | `--scan-keyframes STREAM FILE` |

The GUI checks for unsaved state before creation and switches collections
after a successful command. The CLI acquires workspace access and formats
the typed results in its existing text format. These steps belong to the
respective input adapters.

PhotoCraft documents a central command registry that serves different
input adapters. MavPlayer takes the same general separation as a reference
and implements its own typed commands against existing services. No
PhotoCraft code or dependency is included. [Architecture](https://github.com/storytold/photocraft/blob/main/docs/architecture.md)
· [MCP conventions](https://github.com/storytold/photocraft/blob/main/docs/mcp.md)

The [packet scan](PACKET-ANALYSIS.md) runs synchronously through the CLI
adapter. An analysis panel can use the same explicit source and stream
arguments when submitting a background task. Runtime discovery and UI task
integration remain open.
