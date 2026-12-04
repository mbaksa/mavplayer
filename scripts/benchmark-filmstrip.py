#!/usr/bin/env python3
"""Run independent filmstrip quality profiles using the release benchmark."""
import argparse
import csv
import json
import math
import os
from pathlib import Path
import subprocess
import statistics

TIERS = ('low', 'standard', 'high', 'very_high', 'ultra')
EXTRACTION_FIELDS = ('targets', 'chapter_skips', 'precise_targets', 'carry_on_targets',
                     'seek_calls', 'seek_failures', 'receive_calls', 'received_frames',
                     'rejected_frames', 'duplicate_frames', 'conversion_failures',
                     'published_frames', 'read_calls', 'send_calls', 'setup_ms',
                     'seek_ms', 'flush_ms', 'receive_ms', 'read_ms', 'send_ms',
                     'convert_ms', 'publish_ms')


def profiles(matrix):
    baseline = [('standard', 'standard')]
    if matrix == 'baseline':
        return baseline
    if matrix == 'frequency':
        return baseline + [(f, 'standard') for f in TIERS if f != 'standard']
    if matrix == 'axes':
        return baseline + [(f, 'standard') for f in TIERS if f != 'standard'] + [
            ('standard', r) for r in TIERS if r != 'standard']
    return baseline + [(f, r) for f in TIERS for r in TIERS if (f, r) != baseline[0]]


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


def validate(report, f, r, runs, warmup, cache_path):
    expected = f'frequency={f},resolution=' + ''.join(part.title() for part in r.split('_'))
    if (report['schema_version'] != 6 or report['benchmark'] != 'filmstrip_generator'
            or report['cache_path'] != cache_path or report['cache_hit_policy'] != 'cache_only'
            or report['profile'] != expected or report['build_profile'] != 'release'
            or report['measured_runs'] != runs or report['warmup_count'] != warmup
            or report['failures'] or report['cancellations']):
        raise ValueError('Unexpected benchmark report metadata')
    rows = report['runs']
    if len(rows) != 2 * (runs + warmup):
        raise ValueError('Unexpected run count')
    measured = []
    measured_hits = []
    for i in range(0, len(rows), 2):
        miss, hit = rows[i:i+2]
        if (miss['cache_state'] != 'miss' or hit['cache_state'] != 'hit'
                or miss['warmup'] != (i < warmup * 2) or hit['warmup'] != miss['warmup']
                or not (miss['output_bytes'] == hit['output_bytes'] > 0)
                or not (miss['samples'] == hit['samples'] > 0)
                or any(not math.isfinite(x['elapsed_ms']) or x['elapsed_ms'] < 0 for x in (miss, hit))):
            raise ValueError('Unexpected cache result or timing')
        m = miss['extraction']
        if (m is None or hit['extraction'] is not None
                or m['published_frames'] != miss['samples']
                or m['targets'] != m['seek_calls'] + m['carry_on_targets'] + m['chapter_skips']
                or m['received_frames'] != (m['published_frames'] + m['duplicate_frames']
                                            + m['rejected_frames'] + m['conversion_failures'])
                or m['seek_failures'] > m['seek_calls']):
            raise ValueError('Inconsistent extraction metrics')
        validate_cache_metrics(miss, hit, cache_path)
        if not miss['warmup']:
            measured.append(miss)
            measured_hits.append(hit)
    return {'requested_samples': report['requested_samples'],
            'thumbnail_width': report['thumbnail_dimensions'][0],
            'thumbnail_height': report['thumbnail_dimensions'][1],
            'miss_median_ms': report['cache_miss']['median_ms'],
            'hit_median_ms': report['cache_hit']['median_ms'],
            'miss_min_ms': report['cache_miss']['min_ms'],
            'miss_max_ms': report['cache_miss']['max_ms'],
            'miss_p95_ms': report['cache_miss']['p95_ms'],
            'samples_median': statistics.median(x['samples'] for x in measured),
            'cache_bytes_median': statistics.median(x['output_bytes'] for x in measured),
            'miss_cpu_median_ms': statistics.median(x['cpu_time_ms'] for x in measured)
            if all(x['cpu_time_ms'] is not None for x in measured) else None,
            'process_peak_rss_bytes': report['peak_rss_bytes'],
            **{f'extraction_{key}_median': statistics.median(x['extraction'][key] for x in measured)
               for key in EXTRACTION_FIELDS},
            **{f'{state}_cache_{key}_median': statistics.median(x['cache_metrics'][key] for x in group)
               for state, group in (('miss', measured), ('hit', measured_hits)) for key in CACHE_FIELDS}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('media', type=Path)
    parser.add_argument('output', type=Path, help='new output directory')
    parser.add_argument('--matrix', choices=('baseline', 'frequency', 'axes', 'full'), default='axes')
    parser.add_argument('--cache-path', choices=('decoded', 'compressed'), default='decoded')
    parser.add_argument('--runs', type=int, default=5)
    parser.add_argument('--warmup', type=int, default=1)
    parser.add_argument('--label', default='unlabeled', help='non-identifying fixture label')
    parser.add_argument('--fixture-kind', choices=('real_media', 'synthetic'), default='real_media')
    parser.add_argument('--cache-storage', help='description of temporary cache storage')
    parser.add_argument('--gpu', help='optional GPU identity')
    args = parser.parse_args()
    if args.runs < 1 or args.warmup < 0:
        parser.error('runs must be positive and warmup nonnegative')
    media = args.media.resolve(strict=True)
    if not media.is_file():
        parser.error('media must be a file')
    root = Path(__file__).resolve().parents[1]
    output = args.output.resolve()
    env = {k: v for k, v in os.environ.items() if not k.startswith('MAV_BENCH_')}
    env.update(MAV_BENCH_MEDIA=str(media), MAV_BENCH_KIND='filmstrip',
               MAV_BENCH_RUNS=str(args.runs), MAV_BENCH_WARMUP=str(args.warmup),
               MAV_BENCH_CACHE_PATH=args.cache_path, MAV_BENCH_LABEL=args.label, MAV_BENCH_FIXTURE_KIND=args.fixture_kind)
    for name, value in [('MAV_BENCH_GPU', args.gpu), ('MAV_BENCH_CACHE_STORAGE', args.cache_storage)]:
        if value:
            env[name] = value
    # Capture provenance before creating output files (which may be inside the repository).
    for name, cmd in [('MAV_BENCH_COMMIT', ['git', 'rev-parse', 'HEAD']),
                      ('MAV_BENCH_DIRTY', ['git', 'status', '--porcelain'])]:
        try:
            value = subprocess.check_output(cmd, cwd=root, text=True).strip()
            env[name] = str(bool(value)).lower() if name.endswith('DIRTY') else value
        except (OSError, subprocess.CalledProcessError):
            pass
    output.mkdir(parents=True, exist_ok=False)
    rows = []
    fields = ['frequency', 'resolution', 'cache_path', 'status', 'report',
              'requested_samples', 'thumbnail_width', 'thumbnail_height', 'miss_median_ms', 'hit_median_ms',
              'miss_min_ms', 'miss_max_ms', 'miss_p95_ms', 'samples_median', 'cache_bytes_median',
              'miss_cpu_median_ms', 'process_peak_rss_bytes']
    fields += [f'extraction_{key}_median' for key in EXTRACTION_FIELDS]
    fields += [f'{state}_cache_{key}_median' for state in ('miss', 'hit') for key in CACHE_FIELDS]
    cases = profiles(args.matrix)
    for i, (f, r) in enumerate(cases, 1):
        stem = f'{f}-{r}'
        report_path = output / (stem + '.json')
        row = dict(frequency=f, resolution=r, cache_path=args.cache_path, status='failed', report=report_path.name)
        env.update(MAV_BENCH_PROFILE=f, MAV_BENCH_RESOLUTION=r, MAV_BENCH_OUTPUT=str(report_path))
        print(f'[{i}/{len(cases)}] {f} / {r}', flush=True)
        with (output / (stem + '.log')).open('w', encoding='utf-8') as log:
            result = subprocess.run(['cargo', 'test', '--locked', '--release', 'benchmark_media_cache', '--',
                                     '--ignored', '--nocapture', '--test-threads=1'], cwd=root, env=env,
                                    stdout=log, stderr=subprocess.STDOUT)
        if result.returncode == 0:
            try:
                row.update(validate(json.loads(report_path.read_text(encoding='utf-8')), f, r, args.runs, args.warmup, args.cache_path))
                row['status'] = 'ok'
                print(f"  {row['miss_median_ms']:.3f} ms miss, {row['hit_median_ms']:.3f} ms hit", flush=True)
            except (OSError, ValueError, KeyError, TypeError) as exc:
                print(f'  Invalid report: {exc}', flush=True)
        else:
            print(f'  Failed; inspect {stem}.log', flush=True)
        rows.append(row)
        with (output / 'summary.csv').open('w', encoding='utf-8', newline='') as stream:
            writer = csv.DictWriter(stream, fieldnames=fields)
            writer.writeheader()
            writer.writerows(rows)
        if i == 1 and row['status'] != 'ok':
            raise SystemExit('Baseline failed; fix it before running other profiles')
    print(f'Results: {output / "summary.csv"}', flush=True)
    if any(row['status'] != 'ok' for row in rows):
        raise SystemExit('One or more profiles failed; see summary and individual logs')


if __name__ == '__main__':
    main()
