"""Sample anonymous memory separately from file cache, outside the capped process."""
import datetime
import json
from pathlib import Path
import shlex
import subprocess
import threading
import time


def summarize_window(rows):
    if not rows:
        raise ValueError('no memory samples in the measured window')
    first = {t['name']: t['ticks'] for t in rows[0]['mergeThreads']}
    final = dict(first)
    running = False
    for row in rows:
        for thread in row['mergeThreads']:
            running |= thread['state'] == 'R'
            final[thread['name']] = max(final.get(thread['name'], 0), thread['ticks'])
    ticks = sum(value - first.get(name, 0) for name, value in final.items())
    peak = max(rows, key=lambda row: row['anon'])
    return {'method': 'sampled window plus boundary samples; not exact anonymous high-water',
            'samples': len(rows), 'anonymousPeakBytes': peak['anon'],
            'atAnonymousPeak': peak, 'mergeCpuTicks': ticks,
            'mergesObserved': running or ticks > 0}


class MemorySamples:
    def __init__(self, engine):
        self.engine = engine
        self.stop = threading.Event()
        self.lock = threading.Lock()
        self.values = {'method': '250ms sampled cgroup memory.stat; not exact anonymous high-water',
                       'samples': 0, 'errors': 0, 'anonymousPeakBytes': 0,
                       'filePeakBytes': 0, 'maxMergeThreads': 0}
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def observe(self, row):
        with self.lock:
            self.values['samples'] += 1
            if row['anon'] > self.values['anonymousPeakBytes']:
                self.values['anonymousPeakBytes'] = row['anon']
                self.values['atAnonymousPeak'] = row
            self.values['filePeakBytes'] = max(self.values['filePeakBytes'], row['file'])
            self.values['maxMergeThreads'] = max(self.values['maxMergeThreads'], len(row['mergeThreads']))

    def sample(self):
        engine = self.engine
        # Shell/cat only inside the cgroup: no observer Python interpreter.
        command = ('cat /sys/fs/cgroup/memory.stat; echo THREADS; '
                   'pid=$(cat /ha-run/' + engine.pidfile.name + '); '
                   'for t in /proc/$pid/task/*; do '
                   'test -r "$t/comm" || continue; IFS= read -r comm < "$t/comm" || continue; '
                   'case "$comm" in merge_thread*) IFS= read -r stat < "$t/stat" || continue; '
                   'printf "%s\\t%s\\n" "$comm" "$stat";; esac; done; echo META; cat ' +
                   shlex.quote(('/ha-data/' if engine.volume_name else '/ha-run/') + engine.folder.name + '/docs/meta.json') + ' 2>/dev/null || true')
        output = subprocess.check_output(['docker', 'exec', engine.name, 'sh', '-c', command],
                                         text=True, stderr=subprocess.DEVNULL, timeout=5).splitlines()
        threads, meta = output.index('THREADS'), output.index('META')
        stats = {key: int(value) for key, value in (line.split() for line in output[:threads])}
        mergers = []
        for line in output[threads + 1:meta]:
            name, stat = line.split('\t', 1)
            fields = stat[stat.rfind(')') + 2:].split()
            mergers.append({'name': name, 'state': fields[0], 'ticks': int(fields[11]) + int(fields[12])})
        try:
            segments = len(json.loads('\n'.join(output[meta + 1:]))['segments'])
        except (ValueError, KeyError, TypeError):
            segments = None
        return {'utc': datetime.datetime.now(datetime.timezone.utc).isoformat(),
                'monotonicMs': time.monotonic() * 1000, 'anon': stats['anon'], 'file': stats['file'],
                'kernel': stats.get('kernel'), 'mergeThreads': mergers,
                'segments': segments}

    def run(self):
        with (Path(self.engine.output) / 'memory-samples.jsonl').open('w') as log:
            while not self.stop.is_set():
                try:
                    row = self.sample()
                    self.observe(row)
                    log.write(json.dumps(row) + '\n')
                    log.flush()
                except (OSError, ValueError, KeyError, subprocess.SubprocessError):
                    with self.lock:
                        self.values['errors'] += 1
                self.stop.wait(.25)

    def summary(self):
        with self.lock:
            return dict(self.values)

    def close(self):
        self.stop.set()
        self.thread.join(timeout=10)
        if self.thread.is_alive():
            raise RuntimeError('owned memory sampler did not stop')
