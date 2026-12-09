#!/usr/bin/env python3
"""Benchmark the Linux bitrate CLI and verify packet bins against FFprobe."""

import argparse
from collections import defaultdict
from fractions import Fraction
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time


def ffprobe_bins(media, stream_index, width_ms):
    output = subprocess.check_output([
        'ffprobe', '-v', 'error', '-select_streams', str(stream_index),
        '-show_packets', '-show_streams', '-show_format',
        '-show_entries', 'packet=pts,dts,size:stream=time_base,start_pts:format=start_time',
        '-of', 'json', str(media),
    ])
    probe = json.loads(output)
    stream, = probe['streams']
    time_base = Fraction(stream['time_base'])
    container_start = probe['format'].get('start_time')
    stream_start = stream.get('start_pts')
    if container_start is not None:
        origin = Fraction(container_start)
    elif stream_start is not None:
        origin = stream_start * time_base
    else:
        origin = Fraction(0)
    width = Fraction(width_ms, 1000)
    bins = defaultdict(lambda: [0, 0])
    total_bytes = unplaced_bytes = unplaced_packets = 0
    for packet in probe['packets']:
        size = int(packet['size'])
        total_bytes += size
        timestamp = packet.get('pts', packet.get('dts'))
        if timestamp is None:
            unplaced_bytes += size
            unplaced_packets += 1
            continue
        index = (timestamp * time_base - origin) // width
        bins[index][0] += 1
        bins[index][1] += size
    return dict(bins), {
        'packets': len(probe['packets']),
        'payload_bytes': total_bytes,
        'packets_without_timestamp': unplaced_packets,
        'bytes_without_timestamp': unplaced_bytes,
    }


def run_cli(command, env, rss_file):
    start = time.perf_counter()
    result = subprocess.run(
        ['/usr/bin/time', '-f', '%M', '-o', str(rss_file), *command],
        env=env, stdout=subprocess.PIPE, check=True,
    )
    elapsed_ms = (time.perf_counter() - start) * 1000
    return json.loads(result.stdout), {
        'wall_ms': round(elapsed_ms, 3),
        'peak_rss_kib': int(rss_file.read_text(encoding='ascii')),
    }


def measure_pair(player, media, stream, width_ms):
    with tempfile.TemporaryDirectory(prefix='mavplayer-bitrate-') as name:
        root = Path(name)
        cache = root / 'cache'
        env = dict(os.environ, MAVPLAYER_CONFIG_DIR=str(root / 'config'), XDG_CACHE_HOME=str(cache))
        command = [str(player), '--scan-bitrate', str(stream), str(media), str(width_ms)]
        miss, miss_metrics = run_cli(command, env, root / 'rss')
        hit, hit_metrics = run_cli(command, env, root / 'rss')
        if (miss.pop('cache_status'), hit.pop('cache_status')) != ('stored', 'hit') or miss != hit:
            raise ValueError('Expected identical bitrate reports for the cache miss and cache hit')
        cache_files = [path for path in cache.rglob('*.bin') if path.is_file()]
        if len(cache_files) != 1:
            raise ValueError(f'Expected one bitrate cache file, found {len(cache_files)}')
        return miss, {'miss': miss_metrics, 'hit': hit_metrics, 'cache_bytes': cache_files[0].stat().st_size}


def verify(report, media, stream, width_ms):
    expected_bins, expected_counts = ffprobe_bins(media, stream, width_ms)
    actual_bins = {b['index']: [b['packets'], b['payload_bytes']] for b in report['bins']}
    actual_counts = report['packets']['counts']
    if actual_bins != expected_bins or len(actual_bins) != len(report['bins']):
        raise ValueError('Bitrate bins differ from FFprobe')
    if any(actual_counts[key] != value for key, value in expected_counts.items()):
        raise ValueError('Packet totals differ from FFprobe')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('media', type=Path)
    parser.add_argument('output', type=Path, help='New JSON results file')
    parser.add_argument('--compare', type=Path, help='Another path to the same media, for example on a NAS')
    parser.add_argument('--player', type=Path, default=Path('target/release/mavplayer'))
    parser.add_argument('--stream', type=int, required=True)
    parser.add_argument('--width-ms', type=int, default=1000)
    parser.add_argument('--runs', type=int, default=6)
    args = parser.parse_args()
    if args.runs < 1 or args.stream < 0 or not 1 <= args.width_ms <= 60000:
        parser.error('Use a positive run count, a nonnegative stream index and a bin width of 1–60000 ms')
    if args.output.exists():
        parser.error('Output already exists')

    player = args.player.resolve(strict=True)
    sources = {'primary': args.media.resolve(strict=True)}
    if args.compare is not None:
        sources['comparison'] = args.compare.resolve(strict=True)
    runs = {label: [] for label in sources}
    report = None
    for round_index in range(args.runs + 1):
        labels = list(sources) if round_index % 2 == 0 else list(reversed(sources))
        for label in labels:
            observed, metrics = measure_pair(player, sources[label], args.stream, args.width_ms)
            if report is None:
                report = observed
            if observed != report:
                raise ValueError('Reports differ between benchmark runs or source paths')
            if round_index:
                runs[label].append(metrics)

    verify(report, sources['primary'], args.stream, args.width_ms)
    result = {
        'schema_version': 1,
        'stream': args.stream,
        'width_ms': args.width_ms,
        'source_bytes': sources['primary'].stat().st_size,
        'ffprobe': subprocess.check_output(['ffprobe', '-version'], text=True).splitlines()[0],
        'packet_counts': report['packets']['counts'],
        'statistics': report['statistics'],
        'results': {
            label: {
                'runs': samples,
                'median_wall_ms': {
                    phase: statistics.median(sample[phase]['wall_ms'] for sample in samples)
                    for phase in ('miss', 'hit')
                },
            }
            for label, samples in runs.items()
        },
    }
    with args.output.open('x', encoding='utf-8') as output:
        json.dump(result, output, indent=2, allow_nan=False)
        output.write('\n')


if __name__ == '__main__':
    main()
