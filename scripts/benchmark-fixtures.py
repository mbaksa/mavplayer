#!/usr/bin/env python3
"""Generate a reproducible synthetic input and optionally smoke-test both generators."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess


def run(command, **kwargs):
    return subprocess.run(command, check=True, **kwargs)


CACHE_FIELDS = tuple(f'{stage}_{unit}' for stage in
                     ('jpeg_encode', 'jpeg_decode', 'index_read', 'payload_read', 'cache_write')
                     for unit in ('calls', 'ms'))


def validate_cache_metrics(miss, hit, cache_path):
    n = miss['samples']
    for row, is_hit in ((miss, False), (hit, True)):
        m = row['cache_metrics']
        expected = {'jpeg_encode': 0 if is_hit else n,
                    'jpeg_decode': n if cache_path == 'decoded' else 0,
                    'index_read': int(is_hit), 'payload_read': n if is_hit else 0,
                    'cache_write': int(not is_hit)}
        if m is None or any(m[k + '_calls'] != v or not (0 <= m[k + '_ms'] < float('inf'))
                            for k, v in expected.items()):
            raise ValueError('Inconsistent cache metrics')


def validate(report, kind, cache_path):
    assert report['schema_version'] == 6
    assert report['cache_path'] == cache_path
    assert report['cache_hit_policy'] == 'cache_only'
    assert report['benchmark'] == kind + '_generator'
    assert report['fixture_kind'] == 'synthetic'
    assert report['build_profile'] == 'release'
    assert not report['duration_overridden'] and not report['stream_overridden']
    assert abs(report['duration_seconds'] - 12) < 0.1
    assert report['stream_index'] == (0 if kind == 'filmstrip' else 1)
    assert report['codec'] == ('mpeg4' if kind == 'filmstrip' else 'pcm_s16le')
    assert report['source_resolution'] == ('640x360' if kind == 'filmstrip' else None)
    assert report['failures'] == report['cancellations'] == 0
    assert report['measured_runs'] == 2 and report['warmup_count'] == 1
    rows = report['runs']
    assert len(rows) == 6
    for i in range(0, len(rows), 2):
        miss, hit = rows[i:i+2]
        assert (miss['cache_state'], hit['cache_state']) == ('miss', 'hit')
        assert miss['warmup'] == hit['warmup'] == (i == 0)
        assert miss['samples'] == hit['samples'] == (20 if kind == 'filmstrip' else 4096)
        assert miss['output_bytes'] == hit['output_bytes'] > 0
        assert miss['elapsed_ms'] >= 0 and hit['elapsed_ms'] >= 0
        m = miss['extraction']
        assert hit['extraction'] is None
        if m is not None:
            assert m['published_frames'] == miss['samples']
            assert m['targets'] == m['seek_calls'] + m['carry_on_targets'] + m['chapter_skips']
            assert m['received_frames'] == (m['published_frames'] + m['duplicate_frames']
                                            + m['rejected_frames'] + m['conversion_failures'])
            assert m['seek_failures'] <= m['seek_calls']
        assert (m is not None) == (kind == 'filmstrip')
        if kind == 'filmstrip':
            validate_cache_metrics(miss, hit, cache_path)
        else:
            assert miss['cache_metrics'] is None and hit['cache_metrics'] is None


def main():
    if not __debug__:
        raise RuntimeError("Run without Python optimization (-O); smoke assertions are required")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path, help='new directory; existing directories are refused')
    parser.add_argument('--ffmpeg', default='ffmpeg', help='fixture encoder executable')
    parser.add_argument('--generate-only', action='store_true')
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1]
    ffmpeg = args.ffmpeg
    version = run([ffmpeg, '-version'], capture_output=True, text=True).stdout.splitlines()[0]
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    media = output / 'synthetic-av-v1.mkv'
    recipe = ['-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=25',
              '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000',
              '-map', '0:v:0', '-map', '1:a:0', '-t', '12',
              '-c:v', 'mpeg4', '-q:v', '5', '-g', '25', '-bf', '0',
              '-pix_fmt', 'yuv420p', '-threads:v', '1', '-c:a', 'pcm_s16le',
              '-map_metadata', '-1', '-fflags', '+bitexact', '-flags:v', '+bitexact',
              '-flags:a', '+bitexact']
    run([ffmpeg, '-hide_banner', '-loglevel', 'error', '-nostdin', '-n', *recipe, str(media)])
    manifest = {'fixture_recipe': 'synthetic-av-v1', 'encoder': version,
                'arguments': recipe, 'sha256': hashlib.sha256(media.read_bytes()).hexdigest(),
                'bytes': media.stat().st_size}
    (output / 'fixture.json').write_text(json.dumps(manifest, indent=2) + '\n', encoding='utf-8')
    if args.generate_only:
        print(f'Fixture created: {media}')
        return
    # Do not let inherited benchmark overrides silently change the smoke fixture.
    env = {k: v for k, v in os.environ.items() if not k.startswith('MAV_BENCH_')}
    env.update(MAV_BENCH_MEDIA=str(media), MAV_BENCH_FIXTURE_KIND='synthetic',
               MAV_BENCH_LABEL='synthetic-av-v1', MAV_BENCH_RUNS='2', MAV_BENCH_WARMUP='1')
    for key, command in [('MAV_BENCH_COMMIT', ['git', 'rev-parse', 'HEAD']),
                         ('MAV_BENCH_DIRTY', ['git', 'status', '--porcelain'])]:
        try:
            value = run(command, cwd=root, capture_output=True, text=True).stdout.strip()
            env[key] = str(bool(value)).lower() if key.endswith('DIRTY') else value
        except (OSError, subprocess.CalledProcessError):
            pass
    for kind, cache_path, stem in (('filmstrip', 'decoded', 'filmstrip'),
                                    ('filmstrip', 'compressed', 'filmstrip-compressed'),
                                    ('waveform', 'waveform', 'waveform')):
        report_path = output / (stem + '.json')
        env.update(MAV_BENCH_KIND=kind, MAV_BENCH_OUTPUT=str(report_path),
                   MAV_BENCH_CACHE_PATH='decoded' if kind == 'waveform' else cache_path)
        run(['cargo', 'test', '--locked', '--release', 'benchmark_media_cache', '--',
             '--ignored', '--nocapture', '--test-threads=1'], cwd=root, env=env)
        validate(json.loads(report_path.read_text(encoding='utf-8')), kind, cache_path)
    print(f'Synthetic smoke checks passed: {output}')


if __name__ == '__main__':
    main()
