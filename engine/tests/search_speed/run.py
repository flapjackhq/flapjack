#!/usr/bin/env python3
"""Release-engine search cost at size, using public settings/batch/task/query APIs."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ha_slice1'))
from step1_probe import Engine, api

WORDS = ('amber birch cedar denim ebony forest granite hazel indigo jade kelp linen '
         'maple navy olive pine quartz rose sage teak umber velvet willow xenon '
         'yellow zinc alpine bronze coral driftwood').split()
LETTERS = list('abcdefghijklmnopqrstuvwxyzαβγδ')
SEARCHABLE = ['name', 'description', 'brand', 'material', 'collection', 'category']


def product(i):
    word = WORDS[i % len(WORDS)]
    return {
        'objectID': str(i),
        'name': f'{word} artisan reading lamp edition {i}',
        'brand': f'{LETTERS[i % 30]} studio {WORDS[(i * 7 + 3) % 30]}',
        'material': f'{WORDS[(i + 11) % 30]} finish on recycled aluminium',
        'collection': f'{word} workshop collection model {i}',
        'category': ['lighting', 'furniture', 'outdoor'][i % 3],
        'price': 25 + i % 500,
        'description': (
            f'The {word} collection brings comfortable light to a reading corner. '
            f'Product {i} has a hand finished shade and an adjustable solid base. '
            f'Its {WORDS[(i + 5) % 30]} surface complements warm natural interiors. '
            'Designed for everyday use in a living room, bedroom or quiet workspace, '
            'this durable lamp combines careful engineering with simple controls. '
            'The flexible arm directs light across books and desk accessories. '
            'A replaceable bulb and standard cable make maintenance straightforward. '
            f'Workshop batch {i // 30}, serial {i}, includes a cotton storage bag, '
            'illustrated assembly instructions and recyclable protective packaging. '
            'Dimensions and finish vary slightly because each shade is made by hand. '
            'Clean with a soft dry cloth and keep away from standing water.'),
    }


def queries():
    def q(text, **extra): return {'query': text, 'hitsPerPage': 20, **extra}
    return {
        'prefix-1': [q(letter) for letter in LETTERS],
        'prefix-2': [q(word[:2]) for word in WORDS],
        'word': [q(word) for word in WORDS],
        'two-words': [q(word + ' artisan') for word in WORDS],
        'typo': [q(word[:-1] + ('x' if word[-1] != 'x' else 'z')) for word in WORDS],
        'filtered-facet': [q(word + ' collection', filters='price >= 25', facets=['category']) for word in WORDS],
        # Empty text cannot be different: distinct filter values make all thirty
        # complete requests different, exercising the empty-query/facet path.
        'empty-facet': [q('', filters=f'price >= {25 + i}', facets=['category']) for i in range(30)],
    }


def summarize(samples):
    if len(samples) != 30 or any(not math.isfinite(r['wall_ms']) or r['wall_ms'] <= 0
                                 or not math.isfinite(r['processing_ms']) or r['processing_ms'] < 0 for r in samples):
        raise ValueError('expected thirty complete, positive wall-time measurements')
    result = {}
    for field, key in [('wall_ms', 'wall'), ('processing_ms', 'processing')]:
        values = sorted(r[field] for r in samples)
        result[key + '_median_ms'] = statistics.median(values)
        result[key + '_p95_ms'] = values[math.ceil(.95 * len(values)) - 1]
    return result


def violations(table):
    errors = []
    for kind, sizes in table.items():
        pairs = [('SMALL', 'LARGE')] + ([('LARGE', 'NIGHTLY')] if 'NIGHTLY' in sizes else [])
        for before, after in pairs:
            previous, current = sizes[before], sizes[after]
            if current['wall_median_ms'] > 3 * previous['wall_median_ms']:
                errors.append(f'{kind} {after} median > 3x {before}')
            if current['wall_p95_ms'] > 100:
                errors.append(f'{kind} {after} p95 > 100 ms')
    return errors


def published(engine, index, result):
    deadline = time.monotonic() + 300
    task = result['taskID']
    while True:
        value = api(engine.base, f'/1/indexes/{index}/task/{task}')
        if value['status'] == 'published': return
        if time.monotonic() >= deadline: raise TimeoutError(f'{index} task {task}: {value}')
        time.sleep(.02)


def seed(engine, index, target_bytes):
    began = time.monotonic()
    print(f'Seeding {index}: {target_bytes} record JSON bytes', flush=True)
    published(engine, index, api(engine.base, f'/1/indexes/{index}/settings', 'PUT', {
        'searchableAttributes': SEARCHABLE, 'attributesForFaceting': ['category'],
        'attributesToRetrieve': ['objectID', 'name', 'category', 'price'],
    }))
    total, count, batches = 0, 0, 0
    while total < target_bytes:
        rows = []
        while len(rows) < 500 and total < target_bytes:
            row = product(count)
            total += len(json.dumps(row, ensure_ascii=False, separators=(',', ':')).encode())
            count += 1
            rows.append({'action': 'addObject', 'body': row})
        response = api(engine.base, f'/1/indexes/{index}/batch', 'POST', {'requests': rows})
        published(engine, index, response)
        batches += 1
    empty = api(engine.base, f'/1/indexes/{index}/query', 'POST', {'query': '', 'hitsPerPage': 0})
    if empty['nbHits'] != count: raise AssertionError(f'{index}: {empty["nbHits"]} hits != {count} published records')
    result = {'records': count, 'json_bytes': total, 'batches': batches, 'seconds': time.monotonic() - began}
    print(f'{index}: {json.dumps(result)}', flush=True)
    return result


def measure(engine, sizes):
    raw = {kind: {size: [] for size in sizes} for kind in queries()}
    # Interleave sizes and rotate which goes first: no cold-large/warm-small bias.
    for kind, requests in queries().items():
        print(f'Measuring {kind}: 30 distinct requests per size', flush=True)
        for n, body in enumerate(requests):
            order = list(sizes)
            if n % 2: order.reverse()
            for size in order:
                began = time.perf_counter_ns()
                try:
                    response = api(engine.base, f'/1/indexes/search_speed_{size.lower()}/query', 'POST', body)
                except Exception as error:
                    raise RuntimeError(f'{kind} {size} sample {n}: query {body["query"]!r} failed') from error
                wall = (time.perf_counter_ns() - began) / 1e6
                if kind not in ('prefix-1', 'prefix-2', 'typo') and response['nbHits'] == 0:
                    raise AssertionError(f'{kind}: seeded query unexpectedly matched nothing: {body}')
                raw[kind][size].append({'wall_ms': wall, 'processing_ms': response['processingTimeMS'],
                                        'hits': response['nbHits'], 'request': body})
    return raw


def render(table):
    lines = ['| Kind | Size | Wall median ms | Wall p95 ms | Engine median ms | Engine p95 ms |',
             '| --- | --- | ---: | ---: | ---: | ---: |']
    for kind, sizes in table.items():
        for size, row in sizes.items():
            lines.append(f'| {kind} | {size} | ' + ' | '.join(f'{row[key]:.3f}' for key in (
                'wall_median_ms', 'wall_p95_ms', 'processing_median_ms', 'processing_p95_ms')) + ' |')
    return '\n'.join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--expected-revision', help='refuse a stale or different build')
    parser.add_argument('--known-red', type=Path, help='enforce the shrinking nightly row list')
    parser.add_argument('--nightly', action='store_true', help='also compare 3 GB against LARGE')
    parser.add_argument('--output', required=True, type=Path, help='small measurements only; fixture data is temporary')
    args = parser.parse_args()
    began = time.monotonic()
    binary = args.binary.resolve()
    info = json.loads(subprocess.check_output([str(binary), 'build-info', '--json'], text=True))
    if info['profile'] != 'release': raise ValueError('search timing requires a release-profile engine')
    if args.expected_revision and info.get('revision') != args.expected_revision:
        raise ValueError('engine revision differs from selected source')
    sizes = {'SMALL': 8_000_000, 'LARGE': 64_000_000}
    if args.nightly: sizes['NIGHTLY'] = 3_000_000_000
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='flapjack-search-speed-') as tmp:
        engine = Engine(binary, Path(tmp) / 'data', {'FLAPJACK_ENV': 'development', 'AWS_EC2_METADATA_DISABLED': 'true'})
        try:
            fixtures = {size: seed(engine, 'search_speed_' + size.lower(), count) for size, count in sizes.items()}
            for size in sizes:
                tree = Path(tmp) / 'data' / ('search_speed_' + size.lower())
                fixtures[size]['disk_bytes_before_queries'] = sum(p.stat().st_size for p in tree.rglob('*') if p.is_file())
            raw = measure(engine, sizes)
        finally:
            engine.close()
            (args.output / 'engine.log').write_bytes(Path(engine.log.name).read_bytes())
    table = {kind: {size: summarize(rows) for size, rows in values.items()} for kind, values in raw.items()}
    errors = violations(table)
    result = {'engine': info, 'binary_sha256': hashlib.sha256(binary.read_bytes()).hexdigest(),
              'fixtures': fixtures, 'samples': raw, 'table': table, 'failures': errors,
              'seconds': time.monotonic() - began,
              'clock': 'wall includes loopback HTTP; processingTimeMS is also recorded without a quantization floor'}
    (args.output / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
    if args.known_red:
        sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
        from nightly_verdict import evaluate
        result['nightly_verdict'] = evaluate('search', {
            kind: [error for error in errors if error.startswith(kind+' ')] for kind in table
        }, args.known_red)
        (args.output / 'result.json').write_text(json.dumps(result, indent=2)+'\n')
    report = render(table)
    print(report, flush=True)
    print(f'GATE COST {result["seconds"] / 60:.3f} minutes (fixture + queries; build measured by workflow)', flush=True)
    print('\n'.join(errors) if errors else 'SEARCH SPEED GREEN', flush=True)
    if 'nightly_verdict' in result:
        print('NIGHTLY VERDICT '+json.dumps(result['nightly_verdict']), flush=True)
    if os.environ.get('GITHUB_STEP_SUMMARY'):
        with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as out: out.write(report + '\n\n' + '\n'.join(errors) + '\n')
    return bool(result.get('nightly_verdict', {}).get('failures', errors))

if __name__ == '__main__': raise SystemExit(main())
