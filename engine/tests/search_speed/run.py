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
from step1_probe import Engine, api, request
if __package__:
    from .phase_metrics import PhaseRows, parse_snapshot, render as render_phases
else:
    from phase_metrics import PhaseRows, parse_snapshot, render as render_phases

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


def valid_timing(sample):
    return all(type(sample[key]) in (int, float) and math.isfinite(sample[key])
               and (sample[key] > 0 if key == 'wall_ms' else sample[key] >= 0)
               for key in ('wall_ms', 'processing_ms'))


# Words every product's description holds; numbers that name one product.
EVERY_RECORD_WORDS = ('comfortable light reading corner product hand finished shade adjustable '
                      'solid base surface complements warm natural interiors designed everyday '
                      'living room bedroom quiet workspace durable lamp combines careful '
                      'engineering simple controls').split()


def tag_queries():
    """One-word rows for the posting-list tag route (`--tag-rows`)."""
    def q(text): return {'query': text, 'hitsPerPage': 20}
    return {
        'every-record-word': [q(word) for word in EVERY_RECORD_WORDS],
        'rare-word': [q(str(1000 + 7 * k)) for k in range(30)],
    }


def summarize(samples):
    if len(samples) != 30 or any(not valid_timing(r) for r in samples):
        raise ValueError('expected thirty complete, positive wall-time measurements')
    result = {}
    for field, key in [('wall_ms', 'wall'), ('processing_ms', 'processing')]:
        values = sorted(r[field] for r in samples)
        result[key + '_median_ms'] = statistics.median(values)
        result[key + '_p95_ms'] = values[math.ceil(.95 * len(values)) - 1]
    return result


class MeasurementFailure(RuntimeError):
    def __init__(self, raw, kind, size, sample, body, elapsed_ms, error, observation_stage="query"):
        self.raw = raw
        self.detail = dict(kind=kind, size=size, sample=sample, request=body, observation_stage=observation_stage,
                           elapsed_ms=elapsed_ms, error_type=type(error).__name__, error=str(error)[:1000])
        # The public API helper reports non-200 answers as (path, status, bytes).
        if error.args and isinstance(error.args[0], tuple) and len(error.args[0]) == 3:
            path, status, data = error.args[0]
            if type(status) is int and isinstance(data, bytes):
                prefix = data[:200].decode('utf-8', errors='replace')
                self.detail.update(http_status=status, body_prefix=prefix, error=f'{path}: HTTP {status}: {prefix}')
        super().__init__(f'{kind} {size} sample {sample}: {observation_stage} for {body["query"]!r} failed ({type(error).__name__}): {self.detail["error"]}')


def measurement_table(raw):
    return {kind: {size: summarize(rows) if len(rows) == 30 else {
        'measured': False, 'samples': len(rows), 'wall_median_ms': None,
        'wall_p95_ms': None, 'processing_median_ms': None, 'processing_p95_ms': None,
    } for size, rows in sizes.items()} for kind, sizes in raw.items()}


def row_failures(table):
    result = {}
    for kind, sizes in table.items():
        pairs = [('SMALL', 'LARGE')] + ([('LARGE', 'NIGHTLY')] if 'NIGHTLY' in sizes else [])
        for before, after in pairs:
            previous, current = sizes[before], sizes[after]
            errors = []
            if previous.get('measured') is False or current.get('measured') is False:
                errors.append('unmeasured: comparison requires thirty samples per size')
            elif current['wall_median_ms'] > 3 * previous['wall_median_ms']:
                errors.append('growth')
            if current.get('measured') is not False and current['wall_p95_ms'] > 100:
                errors.append('tail')
            result[kind+'@'+{'LARGE':'64MB','NIGHTLY':'3GB'}[after]] = errors
    return result


def violations(table):
    return [kind+': '+error for kind, errors in row_failures(table).items() for error in errors]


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


def capture_metrics(base):
    status, data, _ = request(base + '/metrics')
    if status != 200:
        raise ValueError(f'metrics HTTP {status}')
    return parse_snapshot(data.decode('utf-8'))


def measure(engine, sizes, kinds=None, concurrency=1, phase_rows=None):
    kinds = kinds or queries()
    raw = {kind: {size: [] for size in sizes} for kind in kinds}
    phases = PhaseRows(phase_rows if phase_rows is not None else {})
    if concurrency > 1:
        return measure_at_once(engine, sizes, kinds, concurrency, raw, phases)
    # Interleave sizes and rotate which goes first: no cold-large/warm-small bias.
    for kind, requests in kinds.items():
        print(f'Measuring {kind}: 30 distinct requests per size', flush=True)
        for n, body in enumerate(requests):
            order = list(sizes)
            if n % 2: order.reverse()
            for size in order:
                began = None
                observation_stage = 'metrics_before'
                try:
                    # These metrics have no index label: isolate calls so the
                    # existing size interleaving cannot mix their phase totals.
                    before = capture_metrics(engine.base)
                    observation_stage = 'query'
                    began = time.perf_counter_ns()
                    response = api(engine.base, f'/1/indexes/search_speed_{size.lower()}/query', 'POST', body)
                    wall = (time.perf_counter_ns() - began) / 1e6
                    if kind not in ('prefix-1', 'prefix-2', 'typo') and response['nbHits'] == 0:
                        raise AssertionError(f'{kind}: seeded query unexpectedly matched nothing: {body}')
                    sample = {'wall_ms': wall, 'processing_ms': response['processingTimeMS'],
                              'hits': response['nbHits'], 'request': body}
                    if not valid_timing(sample):
                        raise ValueError('expected a positive finite wall time and non-negative finite engine time')
                    raw[kind][size].append(sample)
                    observation_stage = 'metrics_after'
                    phases.add(kind, size, before, capture_metrics(engine.base), 1)
                except Exception as error:
                    elapsed = (time.perf_counter_ns() - began) / 1e6 if began is not None else None
                    raise MeasurementFailure(raw, kind, size, n, body, elapsed, error, observation_stage) from error
    return raw


def measure_at_once(engine, sizes, kinds, concurrency, raw, phases):
    """Each kind's thirty requests, `concurrency` in flight at once, per size."""
    from concurrent.futures import ThreadPoolExecutor

    def one(size, body):
        began = time.perf_counter_ns()
        response = api(engine.base, f'/1/indexes/search_speed_{size.lower()}/query', 'POST', body)
        return {'wall_ms': (time.perf_counter_ns() - began) / 1e6,
                'processing_ms': response['processingTimeMS'], 'hits': response['nbHits'], 'request': body}

    for kind, requests in kinds.items():
        print(f'Measuring {kind}: 30 requests, {concurrency} at once, per size', flush=True)
        for size in sizes:
            try:
                before = capture_metrics(engine.base)
            except Exception as error:
                raise MeasurementFailure(raw, kind, size, 0, requests[0], None, error, 'metrics_before_wave') from error
            with ThreadPoolExecutor(max_workers=concurrency) as pool:
                raw[kind][size] = list(pool.map(lambda body: one(size, body), requests))
            try:
                phases.add(kind, size, before, capture_metrics(engine.base), len(requests))
            except Exception as error:
                raise MeasurementFailure(raw, kind, size, len(requests)-1, requests[-1], None, error, 'metrics_after_wave') from error
    return raw


def render(table):
    lines = ['| Kind | Size | Wall median ms | Wall p95 ms | Engine median ms | Engine p95 ms |',
             '| --- | --- | ---: | ---: | ---: | ---: |']
    for kind, sizes in table.items():
        for size, row in sizes.items():
            lines.append(f'| {kind} | {size} | ' + ' | '.join('unmeasured' if row[key] is None else f'{row[key]:.3f}' for key in (
                'wall_median_ms', 'wall_p95_ms', 'processing_median_ms', 'processing_p95_ms')) + ' |')
    return '\n'.join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--expected-revision', help='refuse a stale or different build')
    parser.add_argument('--known-red', type=Path, help='enforce the shrinking nightly row list')
    parser.add_argument('--nightly', action='store_true', help='also compare 3 GB against LARGE')
    parser.add_argument('--output', required=True, type=Path, help='small measurements only; fixture data is temporary')
    parser.add_argument('--tag-rows', action='store_true', help='measure the one-word tag rows instead')
    parser.add_argument('--concurrency', type=int, default=1, help='requests in flight at once per kind')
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
    measurement_error = None
    phase_rows = {}
    with tempfile.TemporaryDirectory(prefix='flapjack-search-speed-') as tmp:
        engine = Engine(binary, Path(tmp) / 'data', {'FLAPJACK_ENV': 'development', 'AWS_EC2_METADATA_DISABLED': 'true', 'FLAPJACK_QUERY_VARIANT_METRICS': '1'})
        try:
            fixtures = {size: seed(engine, 'search_speed_' + size.lower(), count) for size, count in sizes.items()}
            for size in sizes:
                tree = Path(tmp) / 'data' / ('search_speed_' + size.lower())
                fixtures[size]['disk_bytes_before_queries'] = sum(p.stat().st_size for p in tree.rglob('*') if p.is_file())
            try:
                raw = measure(engine, sizes, tag_queries() if args.tag_rows else None, args.concurrency, phase_rows)
            except MeasurementFailure as error:
                raw, measurement_error = error.raw, error.detail
                print(str(error), flush=True)
        finally:
            engine.close()
            (args.output / 'engine.log').write_bytes(Path(engine.log.name).read_bytes())
    table = measurement_table(raw)
    errors = violations(table)
    if measurement_error is not None:
        errors.append("measurement failed: " + measurement_error["error"])
    result = {'engine': info, 'binary_sha256': hashlib.sha256(binary.read_bytes()).hexdigest(),
              'fixtures': fixtures, 'samples': raw, 'table': table, 'phase_metrics': phase_rows,
              'phase_metric_notes': 'Global search metrics: per-call deltas summed by shape/size preserve interleaving; concurrent rows use one wave delta. Scrapes excluded from query wall time. Inclusive/worker phases overlap; absent observations are not zero. Expensive variant diagnostics ON.', 'row_failures': row_failures(table), 'failures': errors,
              'seconds': time.monotonic() - began,
              'clock': 'wall includes loopback HTTP; processingTimeMS is also recorded without a quantization floor'}
    if measurement_error is not None:
        result['measurement_error'] = measurement_error
    (args.output / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
    if args.known_red:
        sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
        from nightly_verdict import evaluate
        result['nightly_verdict'] = evaluate('search', result['row_failures'], args.known_red)
        if measurement_error is not None:
            result['nightly_verdict']['failures'].append('measurement failed: ' + measurement_error['error'])
        (args.output / 'result.json').write_text(json.dumps(result, indent=2)+'\n')
    report = render(table) + render_phases(phase_rows)
    print(report, flush=True)
    print(f'GATE COST {result["seconds"] / 60:.3f} minutes (fixture + queries; build measured by workflow)', flush=True)
    print('\n'.join(errors) if errors else 'SEARCH SPEED GREEN', flush=True)
    if 'nightly_verdict' in result:
        print('NIGHTLY VERDICT '+json.dumps(result['nightly_verdict']), flush=True)
    if os.environ.get('GITHUB_STEP_SUMMARY'):
        with open(os.environ['GITHUB_STEP_SUMMARY'], 'a') as out: out.write(report + '\n\n' + '\n'.join(errors) + '\n')
    return bool(result.get('nightly_verdict', {}).get('failures', errors))

if __name__ == '__main__': raise SystemExit(main())
