#!/usr/bin/env python3
"""Manual, report-only comparison on one isolated hosted worker per corpus."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import secrets
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

SPEED = Path(__file__).resolve().parents[1] / 'search_speed'
sys.path.insert(0, str(SPEED))
# These existing owners define the records and thirty natural two-word queries.
from run import product, queries, SEARCHABLE
from natural import prepare

IMAGES = {
    'typesense': 'typesense/typesense:30.2@sha256:610f2d34b1f93d00762869da2c67736775e5798d19a2c8b91b014b8a0cc1e110',
    'meilisearch': 'getmeili/meilisearch:v1.59.0@sha256:159db8c7967f7443f7f4b73fe0382e31cbdc27727641d9867d246c71685ad0e5',
}
INDEX = 'products'
TIMEOUT = 300


def cases():
    core = ['reading lamp', 'reading la', 'reading l', 'reading lamx',
            'a', 'wo', 'reading lamp shade', 'lamp 2960001']
    return ([{'shape': q, 'query': q} for q in core] +
            [{'shape': 'natural-two-word', 'query': q['query']} for q in queries()['two-words']])


def search_request(engine, query, exhaustive=False):
    if engine == 'ours':
        return {'query': query, 'hitsPerPage': 20}
    if engine == 'typesense':
        result = {'q': query, 'query_by': ','.join(SEARCHABLE), 'per_page': 20}
        if exhaustive:
            result['exhaustive_search'] = True
        return result
    return {'q': query, 'limit': 20}


def answer(engine, body):
    if engine == 'ours':
        exact = body.get('exhaustiveNbHits')
        if exact is None and isinstance(body.get('exhaustive'), dict):
            exact = body['exhaustive'].get('nbHits')
        return dict(total=body.get('nbHits'), processing_ms=body.get('processingTimeMS'),
                    exact=exact, cutoff_observed=None,
                    semantics='engine exhaustiveNbHits/exhaustive.nbHits',
                    reported_flags={k:body[k] for k in ('exhaustive', 'exhaustiveNbHits') if k in body},
                    hit_ids=[r.get('objectID') for r in body.get('hits', [])])
    if engine == 'typesense':
        cutoff = body.get('search_cutoff')
        return dict(total=body.get('found'), processing_ms=body.get('search_time_ms'),
                    exact=False if cutoff is True else None, cutoff_observed=cutoff,
                    semantics='found; no independent count-exhaustiveness flag',
                    reported_request_params={k:v for k,v in (body.get('request_params') or {}).items()
                        if k in ('collection_name','q','query_by','per_page','page','exhaustive_search','num_typos','max_candidates','drop_tokens_threshold','typo_tokens_threshold')},
                    hit_ids=[r.get('document', {}).get('objectID') for r in body.get('hits', [])])
    return dict(total=body.get('estimatedTotalHits'), processing_ms=body.get('processingTimeMs'),
                exact=False, cutoff_observed=body.get('degraded'),
                semantics='estimatedTotalHits; default cutoff',
                hit_ids=[r.get('objectID') for r in body.get('hits', [])])


def quantiles(values):
    if not values:
        return None
    values = sorted(values)
    return {'n': len(values), 'p50': statistics.median(values),
            'p95': values[math.ceil(.95 * len(values)) - 1],
            'p99': values[math.ceil(.99 * len(values)) - 1], 'max': values[-1]}


def summarize(rows, expected=None):
    good = [r for r in rows if r.get('status') == 200 and not r.get('error')]
    finite = lambda v: type(v) in (int, float) and math.isfinite(v) and v >= 0
    expected = len(rows) if expected is None else expected
    return {'sent': len(rows), 'expected': expected, 'answered': len(good),
            'complete': bool(rows) and len(good) == len(rows) == expected and all(finite(r.get('header_ms')) for r in good),
            'refused': sum(r.get('status') == 503 for r in rows),
            'unanswered': sum(r.get('status') is None for r in rows),
            'errors': len(rows) - len(good),
            'headers': quantiles([r['header_ms'] for r in good if finite(r.get('header_ms'))]),
            'processing': quantiles([r['processing_ms'] for r in good if finite(r.get('processing_ms'))]),
            'over_2s': sum((r.get('header_ms') or r.get('elapsed_ms', 0)) > 2000 for r in rows)}


def request(base, path, method='GET', body=None, headers=None, raw=False):
    payload = body if isinstance(body, bytes) else (json.dumps(body, ensure_ascii=False).encode() if body is not None else None)
    h = dict(headers or {})
    if payload is not None:
        h.setdefault('Content-Type', 'application/json')
    req = urllib.request.Request(base + path, data=payload, headers=h, method=method)
    began = time.perf_counter_ns()
    result = {'status': None}
    try:
        try:
            response = urllib.request.urlopen(req, timeout=TIMEOUT)
        except urllib.error.HTTPError as error:
            response = error
        header_ms = (time.perf_counter_ns() - began) / 1e6
        result.update(status=response.status, header_ms=header_ms)
        with response:
            data = response.read()
        result['elapsed_ms'] = (time.perf_counter_ns() - began) / 1e6
        result['body'] = data if raw else json.loads(data)
        return result
    except Exception as error:
        # URL/exception strings can carry credentials. Retain the type only.
        result.update(elapsed_ms=(time.perf_counter_ns() - began) / 1e6, error=type(error).__name__)
        return result


def checked(result, accepted=(200, 201, 202)):
    if result['status'] not in accepted or result.get('error'):
        raise RuntimeError(f"request failed: status={result['status']}, error={result.get('error')}")
    return result['body']


def check_import(data, expected):
    rows = [json.loads(line) for line in data.splitlines() if line]
    if len(rows) != expected:
        raise ValueError('import response count mismatch')
    if any(r.get('success') is not True for r in rows):
        raise ValueError('import rejected one or more records')


def docker(*args):
    return subprocess.check_output(['docker', *args], text=True).strip()


class AcknowledgedDataLost(RuntimeError):
    pass


def run_wave(one):
    gate = threading.Barrier(21)
    def ready(i):
        gate.wait()
        return one(i)
    with ThreadPoolExecutor(max_workers=20) as pool:
        try:
            futures = [pool.submit(ready,i) for i in range(20)]
            gate.wait()
            return [f.result() for f in futures]
        finally:
            gate.abort()


def unfinished_work(sample):
    # A server/proxy deadline can return headers while a blocking search keeps
    # running. Preserve that response, but do not let it bias the next row.
    return sample.get('status') is None or bool(sample.get('error')) or sample.get('status') in (408,504)


def isolate_unanswered(server, row):
    if any(unfinished_work(r) for r in row['alone']+row['at_20']):
        server.restart()
        return True
    return False


def verify_data_ownership(root):
    expected = os.getuid()
    count = 0
    for entry in [root, *root.rglob('*')]:
        if entry.lstat().st_uid != expected:
            raise PermissionError('foreign owner in the isolated experiment data')
        count += 1
    return {'uid':expected, 'entries':count, 'verified':True}


class Container:
    def __init__(self, engine, image, root, memory):
        self.engine, self.root, self.cid = engine, root, None
        self.ingested = 0
        self.key = secrets.token_hex(24)
        self.stop_sampling = threading.Event()
        self.memory = {'rss_peak_bytes': 0, 'rss_end_bytes': None, 'samples': 0,
                       'definition': 'sum of VmRSS for container init and its process descendants; shared pages may be counted more than once'}
        data = root / 'data'; data.mkdir(mode=0o700)
        env = root / 'env'; env.touch(mode=0o600)
        if engine == 'ours':
            entries = {'FLAPJACK_ADMIN_KEY': self.key, 'FLAPJACK_ENV': 'development',
                       'AWS_EC2_METADATA_DISABLED': 'true'}
            self.headers = {'X-Algolia-Application-Id': 'competitor-baseline', 'X-Algolia-API-Key': self.key}
            command = ['/engine/flapjack', '--bind-addr', '0.0.0.0:7700', '--data-dir', '/data']
            internal, health = 7700, '/health'
        elif engine == 'typesense':
            entries = {'TYPESENSE_API_KEY': self.key, 'TYPESENSE_DATA_DIR': '/data', 'TYPESENSE_ENABLE_CORS': 'false'}
            self.headers = {'X-TYPESENSE-API-KEY': self.key}
            command = []
            internal, health = 8108, '/health'
        else:
            entries = {'MEILI_MASTER_KEY': self.key, 'MEILI_ENV': 'production', 'MEILI_NO_ANALYTICS': 'true', 'MEILI_DB_PATH': '/data/data.ms'}
            self.headers = {'Authorization': 'Bearer ' + self.key}
            command = []
            internal, health = 7700, '/health'
        env.write_text(''.join(f'{k}={v}\n' for k, v in entries.items()))
        self.internal, self.health = internal, health
        self.cid = docker('run', '-d', '--platform', 'linux/amd64', '--cpus', '8',
                          '--memory', str(memory), '--memory-swap', str(memory), '--pids-limit', '1024',
                          '--user', f'{os.getuid()}:{os.getgid()}', '--workdir', '/data',
                          '--publish', f'127.0.0.1::{internal}', '--env-file', str(env),
                          '--mount', f'type=bind,source={data},target=/data', image, *command)
        try:
            port = json.loads(docker('inspect', '--format', '{{json .NetworkSettings.Ports}}', self.cid))[f'{internal}/tcp'][0]['HostPort']
            self.base = f'http://127.0.0.1:{port}'
            self.pid = int(docker('inspect', '--format', '{{.State.Pid}}', self.cid))
            self.sampler = threading.Thread(target=self.sample_memory, daemon=True)
            self.sampler.start()
            deadline = time.monotonic() + 180
            while True:
                r = request(self.base, health, headers=self.headers)
                if r['status'] == 200:
                    break
                state = json.loads(docker('inspect', '--format', '{{json .State}}', self.cid))
                if not state['Running'] or time.monotonic() >= deadline:
                    raise RuntimeError(f"container readiness failed, OOMKilled={state.get('OOMKilled')}")
                time.sleep(.2)
        except BaseException as error:
            self.close()
            error.container_diagnostic = {'memory': self.memory, 'state': {k: self.state.get(k) for k in ('OOMKilled', 'ExitCode', 'Running', 'Removed')}, 'log': self.log}
            raise

    def sample_memory(self):
        while not self.stop_sampling.is_set():
            pending, seen, total = [self.pid], set(), 0
            while pending:
                pid = pending.pop()
                if pid in seen:
                    continue
                seen.add(pid)
                try:
                    for line in Path(f'/proc/{pid}/status').read_text().splitlines():
                        if line.startswith('VmRSS:'):
                            total += int(line.split()[1]) * 1024
                    pending.extend(map(int, Path(f'/proc/{pid}/task/{pid}/children').read_text().split()))
                except (FileNotFoundError, ProcessLookupError, PermissionError):
                    pass
            if total > 0:
                self.memory.update(rss_end_bytes=total, samples=self.memory['samples'] + 1)
                self.memory['rss_peak_bytes'] = max(total, self.memory['rss_peak_bytes'])
            self.stop_sampling.wait(.1)

    def call(self, path, method='GET', body=None, raw=False):
        return checked(request(self.base, path, method, body, self.headers, raw))

    def wait_task(self, task):
        deadline = time.monotonic() + 1800
        while True:
            if self.engine == 'ours':
                result = self.call(f'/1/indexes/{INDEX}/task/{task}')
                if result['status'] == 'published': return
            else:
                result = self.call(f'/tasks/{task}')
                if result['status'] == 'succeeded': return
                if result['status'] in ('failed', 'canceled'):
                    raise RuntimeError(f"task {task} {result['status']}")
            if time.monotonic() >= deadline:
                raise TimeoutError(f'task {task} not published within setup ceiling')
            time.sleep(.05)

    def configure(self):
        if self.engine == 'ours':
            result = self.call(f'/1/indexes/{INDEX}/settings', 'PUT', {'searchableAttributes': SEARCHABLE})
            self.wait_task(result['taskID'])
            return self.call(f'/1/indexes/{INDEX}/settings')
        if self.engine == 'typesense':
            fields = [{'name': 'objectID', 'type': 'string'}]
            fields += [{'name': field, 'type': 'string'} for field in SEARCHABLE]
            fields += [{'name': 'price', 'type': 'int32'}]
            self.call('/collections', 'POST', {'name': INDEX, 'fields': fields})
            return self.call(f'/collections/{INDEX}')
        self.wait_task(self.call('/indexes', 'POST', {'uid': INDEX, 'primaryKey': 'objectID'})['taskUid'])
        self.wait_task(self.call(f'/indexes/{INDEX}/settings', 'PATCH', {'searchableAttributes': SEARCHABLE})['taskUid'])
        return self.call(f'/indexes/{INDEX}/settings')

    def record_count(self):
        if self.engine == 'ours':
            return next(r['entries'] for r in self.call('/1/indexes')['items'] if r['name'] == INDEX)
        if self.engine == 'typesense':
            return self.call(f'/collections/{INDEX}')['num_documents']
        return self.call(f'/indexes/{INDEX}/stats')['numberOfDocuments']

    def restart(self):
        state = json.loads(docker('inspect', '--format', '{{json .State}}', self.cid))
        if state['OOMKilled'] or not state['Running']:
            raise RuntimeError(f"container stopped, OOMKilled={state['OOMKilled']}; later rows unmeasured")
        docker('restart', '--time', '10', self.cid)
        port = json.loads(docker('inspect', '--format', '{{json .NetworkSettings.Ports}}', self.cid))[f'{self.internal}/tcp'][0]['HostPort']
        self.base = f'http://127.0.0.1:{port}'
        self.pid = int(docker('inspect', '--format', '{{.State.Pid}}', self.cid))
        deadline = time.monotonic()+180
        while request(self.base,self.health,headers=self.headers)['status'] != 200:
            if time.monotonic() >= deadline: raise TimeoutError('isolation restart not ready')
            time.sleep(.2)
        actual = self.record_count()
        if actual < self.ingested:
            raise AcknowledgedDataLost(f'after isolation restart metadata has{actual} of{self.ingested} acknowledged records')
        if actual != self.ingested: raise ValueError('record count changed across isolation restart')

    def ingest(self, source):
        began, count, batches = time.monotonic(), 0, 0
        with source.open() as stream:
            while True:
                rows = []
                for _ in range(10000):
                    line = stream.readline()
                    if not line: break
                    rows.append(json.loads(line))
                if not rows: break
                if self.engine == 'ours':
                    result = self.call(f'/1/indexes/{INDEX}/batch', 'POST', {'requests': [{'action': 'addObject', 'body': r} for r in rows]})
                    self.wait_task(result['taskID'])
                elif self.engine == 'typesense':
                    # Typesense reserves id; the original objectID and every field stay intact.
                    payload = '\n'.join(json.dumps(dict(r, id=r['objectID']), ensure_ascii=False) for r in rows).encode()
                    check_import(self.call(f'/collections/{INDEX}/documents/import?action=create', 'POST', payload, raw=True), len(rows))
                else:
                    self.wait_task(self.call(f'/indexes/{INDEX}/documents', 'POST', rows)['taskUid'])
                count += len(rows); batches += 1
                self.ingested = count
                if batches % 200 == 0:
                    print('IMPORTED', self.engine, count, flush=True)
        actual = self.record_count()
        if actual < count:
            raise AcknowledgedDataLost(f'ingest metadata has{actual} of{count} acknowledged records')
        if actual != count:
            raise AssertionError(f'ingest count {actual} != acknowledged {count}')
        return dict(records=count, batches=batches, seconds=time.monotonic()-began,
                    acknowledgement='10000 records per batch; each task published/succeeded, or each Typesense import line success before next batch',
                    rss_after_ingest_bytes=self.memory['rss_end_bytes'])

    def measure(self, case, exhaustive, alone):
        engine = self.engine
        path = (f'/1/indexes/{INDEX}/query' if engine == 'ours' else
                f'/collections/{INDEX}/documents/search' if engine == 'typesense' else f'/indexes/{INDEX}/search')
        body = search_request(engine, case['query'], exhaustive)
        # Typesense search takes URL parameters, including its boolean option.
        if engine == 'typesense':
            from urllib.parse import urlencode
            url_values = {k: str(v).lower() if type(v) is bool else v for k, v in body.items()}
            path += '?' + urlencode(url_values)
        def one(_):
            r = request(self.base, path, 'GET' if engine == 'typesense' else 'POST',
                        None if engine == 'typesense' else body, self.headers)
            response = r.pop('body', None)
            if r['status'] == 200:
                if not isinstance(response, dict):
                    r['error'] = 'response is not a JSON object'
                else:
                    r.update(answer(engine, response))
            return r
        isolated = []
        for i in range(alone):
            isolated.append(one(i))
            if unfinished_work(isolated[-1]): break
        burst = []
        if len(isolated)==alone and not any(unfinished_work(r) for r in isolated):
            burst = run_wave(one)
        return dict(**case, request=body, mode='exhaustive' if exhaustive else 'default',
                    alone=isolated, at_20=burst, alone_summary=summarize(isolated,alone), at_20_summary=summarize(burst,20))

    def close(self):
        self.stop_sampling.set()
        if hasattr(self, 'sampler'): self.sampler.join(timeout=2)
        if self.memory['samples'] == 0:
            self.memory.update(rss_peak_bytes=None, rss_end_bytes=None)
        if self.cid:
            self.state = json.loads(docker('inspect', '--format', '{{json .State}}', self.cid))
            raw = subprocess.run(['docker', 'logs', '--tail', '80', self.cid], capture_output=True, text=True)
            # Only a random local test key exists in this container. Redact before retaining.
            self.log = (raw.stdout + raw.stderr).replace(self.key, '[redacted]')[-20000:]
            subprocess.run(['docker', 'rm', '-f', self.cid], check=True, stdout=subprocess.DEVNULL)
            self.state['Removed'] = True
            self.cid = None


def fixture(root, kind, smoke):
    if kind == 'natural' and not smoke:
        source, metadata = prepare(root)
        if metadata['records'] != 5090436 or metadata['selected_jsonl_sha256'] != '096be32e2b3500f0d074b9a3ec15c400e51b9850190534d53ddf2a90d45ba11a':
            raise ValueError('natural fixture differs from frozen #381 input')
        return source, metadata
    source = root / 'records.jsonl'; total = count = 0; digest = hashlib.sha256()
    with source.open('w') as out:
        while (count < 50 if smoke else total < 3_000_000_000):
            raw = json.dumps(product(count), ensure_ascii=False, separators=(',', ':')).encode()
            out.write(raw.decode() + '\n'); digest.update(raw + b'\n')
            total += len(raw); count += 1
    if not smoke and (count != 3005333 or total != 3000000416):
        raise ValueError('synthetic fixture differs from frozen #381 input')
    return source, dict(records=count, json_bytes=total, selected_jsonl_sha256=digest.hexdigest(),
                        selection='existing search_speed.product in ordinal order, unchanged records')


def render(result):
    lines = ['# Same-worker competitor baseline', '',
             'Headers p50/p95/p99 alone; p99/max at twenty; then engine processing with the same statistics. All values ms. Missing measurements are not zero.', '',
             '| Query | Ours | Typesense default / exhaustive | Meilisearch |', '|---|---|---|---|']
    def cell(engine, query, mode='default'):
        data = result['engines'].get(engine, {})
        matching = [r for r in data.get('rows', []) if (r['shape']=='natural-two-word' if query is None else r['query']==query) and r['mode']==mode]
        if not matching: return 'UNMEASURED: ' + data.get('error', 'not run')
        if query is None:
            if len(matching) != 30: return f'INCOMPLETE natural set {len(matching)}/30'
            isolated = [s for r in matching for s in r['alone']]
            burst = [s for r in matching for s in r['at_20']]
            row = dict(alone=isolated, at_20=burst,
                       alone_summary=summarize(isolated,sum(r['alone_summary']['expected'] for r in matching)),
                       at_20_summary=summarize(burst,sum(r['at_20_summary']['expected'] for r in matching)))
        else:
            row = matching[0]
        def stats(summary, keys, field='headers'):
            q = summary[field]
            return '/'.join(f'{q[k]:.3f}' for k in keys) if q else 'unanswered'
        exact = sorted({str(r.get('exact')) for r in row['alone'] + row['at_20'] if r.get('status') == 200})
        totals = sorted({r['total'] for r in row['alone'] + row['at_20'] if r.get('total') is not None})
        return (stats(row['alone_summary'], ('p50','p95','p99')) + '; ' + stats(row['at_20_summary'], ('p99','max')) +
                '; engine ' + stats(row['alone_summary'], ('p50','p95','p99'), 'processing') + '; ' + stats(row['at_20_summary'], ('p99','max'), 'processing') +
                f'; total={totals}; exact={exact}; sent={row["alone_summary"]["sent"]}/{row["alone_summary"]["expected"]}+{row["at_20_summary"]["sent"]}/{row["at_20_summary"]["expected"]}; errors={row["alone_summary"]["errors"] + row["at_20_summary"]["errors"]}')
    for c in cases():
        lines.append(f"| {c['query']} | {cell('ours', c['query'])} | {cell('typesense', c['query'])} / {cell('typesense', c['query'], 'exhaustive')} | {cell('meilisearch', c['query'])} |")
    lines.append(f"| Natural two-word set, all thirty bodies | {cell('ours', None)} | {cell('typesense', None)} / {cell('typesense', None, 'exhaustive')} | {cell('meilisearch', None)} |")
    lines += ['', '## Ingest and RSS', '']
    for engine, value in result['engines'].items():
        lines.append(f'- {engine}: {json.dumps({k: value.get(k) for k in ("image", "ingest", "memory", "error", "state")})}')
    lines += ['', 'Full settings, processing-time percentiles, per-call counts, flags and timing/error samples are in result.json.',
              'Typesense defaults consider four prefix/typo candidates and stop typo/token dropping once enough results exist; exhaustive_search raises the default candidate limit to10000 and disables those stopping thresholds. Its found has no independent exactness flag, so this does not prove identical tokenization/ranking. Meilisearch reports estimatedTotalHits; its default 1500 ms cutoff is unchanged. Ours reports its own exhaustive flags. Numerical count equality alone is never an exactness claim.',
              'Defaults differ: Typesense candidate dropping/typo thresholds and query_by field weighting, Meilisearch typo lengths 5/9 versus ours 4/8, ranking rules, prefix handling and word splitting. Six searchable fields retain the existing owner order; no custom ranking or cutoff override. Typesense adds only its required id alias. All original fields are unchanged. Repeated queries use each engine’s native cache defaults; no warmup calls discarded. First measured calls remain included. Container engines run sequentially on this same VM, default ranking and background maintenance remain active. Transport is identical one-attempt urllib HTTP/1 with new loopback connections; time ends on headers, body processing clock retained separately.',
              'Three isolated observations per query (p95/p99 therefore maximum, not a precise tail estimate); one twenty-call wave per query. Counts and every partial/censored sample are retained, not repeated. An unanswered call stops its row; pending samples are unmeasured, never invented. The owned process restarts before the next row so abandoned work cannot bias it; stopped/OOM engines leave later rows unmeasured. Natural two-word distribution also retains all thirty query bodies individually. Refusals and timeouts are counted separately and never become fast successful observations.']
    return '\n'.join(lines) + '\n'


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--fixture', choices=['synthetic','natural'], required=True)
    p.add_argument('--image', required=True, help='locally built plain-release Flapjack image')
    p.add_argument('--revision', required=True)
    p.add_argument('--build-info', type=Path, required=True)
    p.add_argument('--output', type=Path, required=True)
    p.add_argument('--smoke', action='store_true')
    a = p.parse_args(); a.output.mkdir(parents=True, exist_ok=True)
    info = json.loads(a.build_info.read_text())
    if info['revision'] != a.revision or info['profile'] != 'release' or 'fault-injection' in info.get('features', []):
        raise ValueError('unexpected source, profile or fault features')
    affinity = len(os.sched_getaffinity(0))
    if affinity != 8: raise ValueError(f'expected eight available CPUs, got {affinity}')
    mem = {r.split(':')[0]: int(r.split()[1])*1024 for r in Path('/proc/meminfo').read_text().splitlines() if r.startswith(('MemTotal:', 'MemAvailable:'))}
    limit = min(mem['MemTotal']-3*1024**3, mem['MemAvailable']-2*1024**3)
    if limit < 8*1024**3: raise ValueError('insufficient available RAM for bounded experiment')
    cpu_model = next((line.split(':',1)[1].strip() for line in Path('/proc/cpuinfo').read_text().splitlines() if line.startswith('model name')), 'unreported')
    result = dict(revision=a.revision, build_info=info, fixture=a.fixture, cpu_affinity=affinity, cpu_model=cpu_model, host_memory=mem,
                  harness_revision=subprocess.check_output(['git','rev-parse','HEAD'],text=True).strip(),
                  owner_hashes={name:hashlib.sha256((SPEED/name).read_bytes()).hexdigest() for name in ('run.py','natural.py')},
                  container_memory_limit_bytes=limit, container_uid_gid=f'{os.getuid()}:{os.getgid()}', container_workdir='/data', engines={}, smoke=a.smoke, complete=False)
    def save():
        (a.output/'result.json').write_text(json.dumps(result, indent=2)+'\n')
        (a.output/'table.md').write_text(render(result))
    save()
    with tempfile.TemporaryDirectory(prefix='competitor-baseline-') as directory:
        root = Path(directory)
        source, result['corpus'] = fixture(root, a.fixture, a.smoke); save()
        for engine in ('ours','typesense','meilisearch'):
            value = result['engines'][engine] = dict(image=a.image if engine=='ours' else IMAGES[engine], rows=[])
            server = None
            try:
                folder = root/engine; folder.mkdir()
                server = Container(engine, value['image'], folder, limit)
                value['image_id'] = docker('inspect', '--format', '{{.Image}}', server.cid)
                value['settings'] = server.configure(); save()
                value['ingest'] = server.ingest(source)
                if value['ingest']['records'] != result['corpus']['records']: raise AssertionError('corpus count mismatch')
                plans = [(case,exhaustive) for case in cases() for exhaustive in ([False,True] if engine=='typesense' else [False])]
                for pos,(case,exhaustive) in enumerate(plans):
                    alone = 1 if a.smoke else 3
                    row = server.measure(case, exhaustive, alone)
                    value['rows'].append(row); save()
                    print('MEASURED', engine, case['query'], 'exhaustive' if exhaustive else 'default', flush=True)
                    if pos+1 < len(plans) and isolate_unanswered(server,row):
                        value['isolation_restarts'] = value.get('isolation_restarts',0)+1; save()
            except AcknowledgedDataLost as error:
                value['error'] = result['correctness_finding'] = str(error); save(); raise
            except Exception as error:
                value['error'] = type(error).__name__ + ': ' + str(error)[:500]
                # No credentials occur in our own errors; subprocess text is never echoed.
                if isinstance(error, subprocess.CalledProcessError): value['error'] = 'container command failed'
                if hasattr(error, 'container_diagnostic'):
                    diagnostic = error.container_diagnostic
                    value.update(memory=diagnostic['memory'], state=diagnostic['state'])
                    (a.output/f'{engine}.log').write_text(diagnostic['log'])
            finally:
                if server:
                    server.close(); value.update(memory=server.memory, acknowledged_records=server.ingested, state={k:server.state.get(k) for k in ('OOMKilled','ExitCode','Running','Removed')})
                    (a.output/f'{engine}.log').write_text(server.log)
                save()
                if (root/engine).exists():
                    value['data_ownership'] = verify_data_ownership(root/engine); save()
                    shutil.rmtree(root/engine)
                    value['data_removed'] = True; save()
        result['execution_complete'] = all(not e.get('error') and len(e['rows'])==len(cases())*(2 if name=='typesense' else 1)
                                           for name,e in result['engines'].items())
        result['complete'] = result['execution_complete'] and all(r['alone_summary']['complete'] and r['at_20_summary']['complete']
                             for e in result['engines'].values() for r in e['rows'])
        save()
    if os.environ.get('GITHUB_STEP_SUMMARY'):
        with open(os.environ['GITHUB_STEP_SUMMARY'],'a') as out: out.write(render(result))
    return 0 if result['complete'] else 1

if __name__ == '__main__': raise SystemExit(main())
