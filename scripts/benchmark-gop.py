#!/usr/bin/env python3
"""Generate controlled GOP fixtures and benchmark the production filmstrip path."""
import argparse
import csv
import hashlib
import json
from pathlib import Path
import subprocess
import sys

GOPS = (1, 12, 25, 50, 125, 250)
FPS = 25
DURATION = 120


def run(command):
    subprocess.run(command, check=True)


def generate(directory, gop):
    media = directory / 'fixture.mkv'
    # Native MPEG-4 encoder avoids optional external encoder dependencies.
    args = ['-f', 'lavfi', '-i', f'testsrc2=size=640x360:rate={FPS}',
            '-t', str(DURATION), '-an', '-c:v', 'mpeg4', '-q:v', '5',
            '-g', str(gop), '-sc_threshold', '0', '-bf', '0', '-pix_fmt', 'yuv420p',
            '-threads:v', '1', '-map_metadata', '-1', '-fflags', '+bitexact',
            '-flags:v', '+bitexact']
    run(['ffmpeg', '-hide_banner', '-loglevel', 'error', '-n', *args, str(media)])
    probe = json.loads(subprocess.check_output([
        'ffprobe', '-v', 'error', '-select_streams', 'v:0', '-show_frames',
        '-show_entries', 'frame=key_frame,best_effort_timestamp_time', '-of', 'json', str(media)], text=True))
    frames = probe['frames']
    indices = [i for i, frame in enumerate(frames) if frame['key_frame'] == 1]
    expected = list(range(0, FPS * DURATION, gop))
    if len(frames) != FPS * DURATION or indices != expected:
        raise ValueError(f'GOP {gop}: unexpected frame count or keyframe placement: '
                         f'{len(frames)} frames, {len(indices)} keyframes')
    with media.open('rb') as stream:
        digest = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
    record = {'recipe': 'controlled-gop-v1', 'codec': 'mpeg4', 'width': 640, 'height': 360,
              'fps': FPS, 'duration_seconds': DURATION, 'gop_frames': gop,
              'frame_count': len(frames), 'keyframe_count': len(indices),
              'keyframe_indices': indices,
              'keyframe_times_seconds': [float(frames[i]['best_effort_timestamp_time']) for i in indices],
              'bytes': media.stat().st_size, 'sha256': digest.hexdigest(), 'arguments': args,
              'encoder': subprocess.check_output(['ffmpeg', '-version'], text=True).splitlines()[0]}
    (directory / 'fixture.json').write_text(json.dumps(record, indent=2) + '\n', encoding='utf-8')
    return media, record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path, help='new output directory')
    parser.add_argument('--gops', nargs='+', type=int, choices=GOPS, default=list(GOPS))
    parser.add_argument('--runs', type=int, default=3)
    parser.add_argument('--warmup', type=int, default=1)
    parser.add_argument('--matrix', choices=('baseline', 'frequency'), default='frequency')
    parser.add_argument('--generate-only', action='store_true')
    args = parser.parse_args()
    if args.runs < 1 or args.warmup < 0 or len(set(args.gops)) != len(args.gops):
        parser.error('positive runs, nonnegative warmup and unique GOPs required')
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    runner = Path(__file__).with_name('benchmark-filmstrip.py').resolve()
    rows = []
    for gop in args.gops:
        print(f'GOP {gop}: generating and verifying fixture', flush=True)
        directory = output / f'gop-{gop:03d}'
        directory.mkdir()
        media, fixture = generate(directory, gop)
        if args.generate_only:
            continue
        result = directory / 'benchmark'
        run([sys.executable, str(runner), str(media), str(result), '--label', f'controlled-gop-{gop}',
             '--fixture-kind', 'synthetic', '--matrix', args.matrix, '--cache-path', 'compressed',
             '--runs', str(args.runs), '--warmup', str(args.warmup)])
        with (result / 'summary.csv').open(encoding='utf-8', newline='') as stream:
            for row in csv.DictReader(stream):
                if row['status'] != 'ok':
                    raise ValueError(f'Failed GOP {gop} profile')
                row['report'] = str((result / row['report']).relative_to(output).as_posix())
                rows.append({'gop_frames': gop, 'source_keyframes': fixture['keyframe_count'],
                             'source_bytes': fixture['bytes'], 'source_sha256': fixture['sha256'], **row})
        with (output / 'summary.csv').open('w', encoding='utf-8', newline='') as stream:
            writer = csv.DictWriter(stream, fieldnames=list(rows[0]))
            writer.writeheader()
            writer.writerows(rows)
    print(f'Results: {output}', flush=True)


if __name__ == '__main__':
    main()
