#!/usr/bin/env python3
"""Describe real camera media and run the existing filmstrip matrix."""
import argparse
import csv
from fractions import Fraction
import json
from pathlib import Path
import statistics
import subprocess
import sys


def number(value):
    try:
        return float(value)
    except (ValueError, TypeError):
        return None


def probe(media):
    data = json.loads(subprocess.check_output([
        'ffprobe', '-v', 'error', '-show_streams', '-show_format', '-of', 'json', str(media)], text=True))
    videos = [s for s in data['streams'] if s['codec_type'] == 'video'
              and not s.get('disposition', {}).get('attached_pic', 0)]
    if len(videos) != 1:
        raise ValueError('Expected exactly one non-cover video stream; ambiguous sources are not supported')
    s = videos[0]
    # Packet flags are a demuxer-level random-access indicator, not a decoded frame census.
    timestamps = []
    key_packets = packets = missing = 0
    with subprocess.Popen(['ffprobe', '-v', 'error', '-select_streams', str(s['index']),
                           '-show_packets', '-show_entries', 'packet=pts_time,flags',
                           '-of', 'compact=p=0:nk=0', str(media)], stdout=subprocess.PIPE,
                          text=True) as proc:
        for line in proc.stdout:
            fields = dict(part.split('=', 1) for part in line.strip().split('|') if '=' in part)
            if 'flags' not in fields:
                continue
            packets += 1
            if 'K' in fields['flags']:
                key_packets += 1
                t = number(fields.get('pts_time'))
                if t is None:
                    missing += 1
                else:
                    timestamps.append(t)
        if proc.wait():
            raise RuntimeError('ffprobe packet scan failed')
    if not packets:
        raise ValueError('No video packets found')
    timestamps.sort()
    gaps = [b-a for a,b in zip(timestamps, timestamps[1:])]
    try:
        fps = float(Fraction(s['avg_frame_rate']))
    except (ValueError, ZeroDivisionError, KeyError):
        fps = None
    return {'stream_index': s['index'], 'codec': s.get('codec_name'), 'codec_profile': s.get('profile'),
            'width': s.get('width'), 'height': s.get('height'), 'pixel_format': s.get('pix_fmt'),
            'avg_fps': fps, 'avg_frame_rate': s.get('avg_frame_rate'), 'has_b_frames': s.get('has_b_frames'),
            'duration_seconds': number(s.get('duration')) or number(data['format'].get('duration')),
            'video_bitrate': number(s.get('bit_rate')), 'container_bitrate': number(data['format'].get('bit_rate')),
            'source_bytes': media.stat().st_size, 'packet_count': packets, 'key_packet_count': key_packets,
            'key_packets_without_pts': missing, 'key_packet_pts_seconds': timestamps,
            'key_packet_gap_min_seconds': min(gaps, default=None),
            'key_packet_gap_median_seconds': statistics.median(gaps) if gaps else None,
            'key_packet_gap_max_seconds': max(gaps, default=None),
            'probe_version': subprocess.check_output(['ffprobe', '-version'], text=True).splitlines()[0]}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('media', type=Path)
    p.add_argument('output', type=Path)
    p.add_argument('--label', required=True, help='Non-identifying label, e.g. a7iv-xavc-hs')
    p.add_argument('--matrix', choices=('baseline', 'frequency', 'axes', 'full'), default='frequency')
    p.add_argument('--runs', type=int, default=3)
    p.add_argument('--warmup', type=int, default=1)
    p.add_argument('--probe-only', action='store_true')
    a = p.parse_args()
    if a.runs < 1 or a.warmup < 0:
        p.error('Positive runs and nonnegative warmup required')
    media = a.media.resolve(strict=True)
    if not media.is_file():
        p.error('Media must be a file')
    out = a.output.resolve()
    out.mkdir(parents=True, exist_ok=False)
    print('Scanning video packets (outside timed benchmark)', flush=True)
    meta = {'schema_version': 1, 'fixture_label': a.label, **probe(media)}
    (out / 'camera.json').write_text(json.dumps(meta, indent=2, allow_nan=False)+'\n', encoding='utf-8')
    print(f"{meta['codec']}, {meta['key_packet_count']} key packets / {meta['packet_count']} packets", flush=True)
    if a.probe_only:
        return
    result = out / 'benchmark'
    subprocess.run([sys.executable, str(Path(__file__).with_name('benchmark-filmstrip.py').resolve()),
                    str(media), str(result), '--label', a.label, '--matrix', a.matrix,
                    '--cache-path', 'compressed', '--runs', str(a.runs), '--warmup', str(a.warmup)], check=True)
    rows = []
    with (result / 'summary.csv').open(encoding='utf-8', newline='') as f:
        for row in csv.DictReader(f):
            report = json.loads((result / row['report']).read_text(encoding='utf-8'))
            if (row['status'] != 'ok' or report['stream_index'] != meta['stream_index']
                    or report['source_bytes'] != meta['source_bytes'] or report['codec'] != meta['codec']):
                raise ValueError('Benchmark and probe metadata disagree')
            row['report'] = 'benchmark/' + row['report']
            rows.append({**{k: v for k,v in meta.items() if k != 'key_packet_pts_seconds'}, **row})
    with (out / 'summary.csv').open('w', encoding='utf-8', newline='') as f:
        writer = csv.DictWriter(f, fieldnames=list(rows[0]))
        writer.writeheader()
        writer.writerows(rows)
    print(f'Results: {out}', flush=True)


if __name__ == '__main__':
    main()
