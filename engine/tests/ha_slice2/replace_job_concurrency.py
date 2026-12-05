#!/usr/bin/env python3
"""Concurrent replace jobs on one writer, and what other customers wait.

Starts one HA engine that writes `jobs` destinations, their temps and one
probe index. Each temp holds `--megabytes` of 5,460-byte records. While every
job stages and commits, a search and a one-record write on the probe index
run in a loop; the result is the worst time until each response's headers
arrived, before and during the jobs.

Local engine:
  python3 tests/ha_slice2/replace_job_concurrency.py <fault-injection binary> \
      --output <dir outside the repo> --work-dir <dir> --megabytes 542
Two-CPU Linux container (release build in the fj-ha-slice1c-target volume,
see tests/ha_slice1/RUN_SHEET.md; --image and --target-volume name others):
  add --container --cpus 2 --memory 4g
The engine's data folder is bind-mounted from --work-dir: on macOS it must be
a folder Docker shares (under /Users), or it lands on the small Docker VM disk.
"""
import argparse
import contextlib
import http.client
import json
import secrets
import subprocess
import sys
import threading
import time
import urllib.parse
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ha_slice1'))
from run import local_store  # noqa: E402
from step1_probe import Engine, ensure_writer, request, _ENGINE_HEADERS  # noqa: E402

RECORD_BYTES = 5460


def text(seed, length):
    state = (seed + 1) & 0xFFFFFFFF
    words = []
    for _ in range(-(-length // 9)):
        state ^= (state << 13) & 0xFFFFFFFF
        state ^= state >> 17
        state ^= (state << 5) & 0xFFFFFFFF
        words.append('word%04x' % (state % 4096))
    return (' '.join(words) + ' ')[:length]


def record(prefix, number):
    doc = {'objectID': f'{prefix}-{number:09}', 'marker': number, 'gen': prefix,
           'title': '', 'description': '', 'details': ''}
    available = RECORD_BYTES - len(json.dumps(doc, separators=(',', ':')).encode())
    third = available // 3
    doc['title'] = text(number, third)
    doc['description'] = text(number + 1, third)
    doc['details'] = text(number + 2, available - third * 2)
    return doc


def ingest(engine, tenant, prefix, count):
    batch = max(1, 2 * 1024 * 1024 // RECORD_BYTES)
    for start in range(0, count, batch):
        body = {'requests': [{'action': 'addObject', 'body': record(prefix, i)}
                             for i in range(start, min(count, start + batch))]}
        deadline = time.monotonic() + 1800  # setup only: a loaded host can stall acks for minutes
        while True:
            status, raw, _ = request(engine.base + f'/1/indexes/{tenant}/batch', 'POST', body, timeout=300)
            if status == 200:
                break
            if status != 503 or time.monotonic() > deadline:
                raise RuntimeError(f'ingest {tenant}: {status} {raw[:300]!r}')
            time.sleep(.5)


def header_delay(base, path, body):
    """Seconds until the response status and headers arrived."""
    parsed = urllib.parse.urlsplit(base)
    connection = http.client.HTTPConnection(parsed.hostname, parsed.port, timeout=600)
    headers = {'Content-Type': 'application/json', **_ENGINE_HEADERS.get(base, {})}
    started = time.monotonic()
    connection.request('POST', path, json.dumps(body), headers)
    response = connection.getresponse()
    delay = time.monotonic() - started
    response.read()
    connection.close()
    return response.status, delay


class Probe:
    def __init__(self, base):
        self.base, self.stop = base, threading.Event()
        self.samples = {'search': [], 'write': []}
        self.statuses = {'search': {}, 'write': {}}

    def loop(self, kind):
        number = 0
        while not self.stop.is_set():
            if kind == 'search':
                status, delay = header_delay(self.base, '/1/indexes/probe/query', {'query': 'word', 'hitsPerPage': 5})
            else:
                number += 1
                status, delay = header_delay(self.base, '/1/indexes/probe/batch', {'requests': [
                    {'action': 'addObject', 'body': {'objectID': f'probe-write-{number % 50}', 'n': number}}]})
            self.samples[kind].append(delay)
            self.statuses[kind][status] = self.statuses[kind].get(status, 0) + 1
            time.sleep(.05)

    def __enter__(self):
        self.threads = [threading.Thread(target=self.loop, args=(kind,), daemon=True) for kind in self.samples]
        for thread in self.threads:
            thread.start()
        return self

    def __exit__(self, *_):
        self.stop.set()
        for thread in self.threads:
            thread.join(timeout=700)

    def summary(self):
        out = {}
        for kind, values in self.samples.items():
            ordered = sorted(values)
            out[kind] = {'count': len(ordered), 'statuses': self.statuses[kind],
                         'worst_ms': round(ordered[-1] * 1000, 1) if ordered else None,
                         'p99_ms': round(ordered[int(len(ordered) * .99)] * 1000, 1) if ordered else None,
                         'median_ms': round(ordered[len(ordered) // 2] * 1000, 1) if ordered else None}
        return out


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('binary', type=Path)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--work-dir', type=Path, required=True)
    parser.add_argument('--megabytes', type=float, default=542)
    parser.add_argument('--jobs', type=int, default=4)
    parser.add_argument('--baseline-seconds', type=float, default=20)
    parser.add_argument('--container', action='store_true')
    parser.add_argument('--cpus', type=float)
    parser.add_argument('--memory')
    parser.add_argument('--image')
    parser.add_argument('--target-volume')
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    args.work_dir.mkdir(parents=True, exist_ok=True)
    records = int(args.megabytes * 1_000_000 // RECORD_BYTES)
    tenants = [f'docs{i}' for i in range(args.jobs)] + [f'temp{i}' for i in range(args.jobs)] + ['probe']
    run_id = uuid.uuid4().hex[:16]
    network = None
    engine_class = Engine
    with contextlib.ExitStack() as stack:
        if args.container:
            from container_engine import ContainerEngine
            network = 'fj-ha-job-' + run_id[:12]
            subprocess.run(['docker', 'network', 'create', network], check=True, stdout=subprocess.DEVNULL)
            stack.callback(subprocess.run, ['docker', 'network', 'rm', network], stdout=subprocess.DEVNULL)
            ContainerEngine.network, ContainerEngine.output = network, args.output
            ContainerEngine.cpus, ContainerEngine.memory = args.cpus, args.memory or ContainerEngine.memory
            ContainerEngine.image = args.image or ContainerEngine.image
            ContainerEngine.target_volume = args.target_volume or ContainerEngine.target_volume
            engine_class = ContainerEngine
        store = stack.enter_context(local_store(run_id, args.output, network))
        bucket, prefix = store.case('replace-job-concurrency-' + secrets.token_hex(4))
        env = {**store.env(), 'FLAPJACK_HA_S3_LOG': '1', 'FLAPJACK_S3_BUCKET': bucket,
               'FLAPJACK_S3_REGION': store.region, 'FLAPJACK_HA_S3_PREFIX': prefix,
               'FLAPJACK_HA_INDEX_IDENTITIES': json.dumps({t: f'{t}-{secrets.token_hex(6)}' for t in tenants}),
               'FLAPJACK_HA_IO_TIMEOUT_MS': '30000', 'FLAPJACK_SNAPSHOT_INTERVAL': '0',
               'FLAPJACK_ENV': 'development', 'FLAPJACK_MAX_RECORD_BYTES': '20000',
               'RUST_LOG': 'warn,flapjack_http::handlers::ha_control=info'}
        root = args.work_dir / run_id
        root.mkdir(parents=True)
        writer = engine_class(args.binary, root / 'writer', env, startup_timeout=600)
        stack.callback(writer.close)
        for tenant in tenants:
            ensure_writer(writer, tenant)
        timings = {'records_per_temp': records, 'record_bytes': RECORD_BYTES}
        started = time.monotonic()
        for i in range(args.jobs):
            ingest(writer, f'docs{i}', 'old', 10)
            ingest(writer, f'temp{i}', 'new', records)
        ingest(writer, 'probe', 'probe', 1000)
        timings['ingest_seconds'] = round(time.monotonic() - started, 1)
        with Probe(writer.base) as baseline:
            time.sleep(args.baseline_seconds)
        jobs = {}
        with Probe(writer.base) as during:
            started = time.monotonic()
            for i in range(args.jobs):
                identity = secrets.token_hex(32)
                status, raw, _ = request(writer.base + '/internal/ha/replace/start', 'POST',
                                         {'id': identity, 'source': f'temp{i}', 'destination': f'docs{i}'})
                if status != 200:
                    raise RuntimeError(f'start docs{i}: {status} {raw[:300]!r}')
                jobs[f'docs{i}'] = {'id': identity}
            pending = set(jobs)
            while pending:
                for destination in sorted(pending):
                    status, raw, _ = request(writer.base + f"/internal/ha/replace/{jobs[destination]['id']}?destination={destination}")
                    state = json.loads(raw)
                    if state['phase'] in ('committed', 'failed'):
                        jobs[destination].update(state=state['state'], seconds=round(time.monotonic() - started, 1))
                        pending.discard(destination)
                time.sleep(1)
        result = {'timings': timings, 'jobs': jobs, 'before_jobs': baseline.summary(), 'during_jobs': during.summary(),
                  'container': {'cpus': args.cpus, 'memory': args.memory} if args.container else None}
        (args.output / 'result.json').write_text(json.dumps(result, indent=2) + '\n')
        print(json.dumps(result, indent=2))


if __name__ == '__main__':
    main()
