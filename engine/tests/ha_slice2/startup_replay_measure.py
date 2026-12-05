#!/usr/bin/env python3
"""Measure existing-disk startup replay against a disposable delayed local store."""
import argparse
import json
from pathlib import Path
import sys
import subprocess
import unittest
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ha_slice1'))
from run import binary_info, local_store
from proof import Slice2Proof


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--work-dir', type=Path, required=True)
    parser.add_argument('--indexes', type=int, required=True)
    parser.add_argument('--slots', type=int, default=2000)
    parser.add_argument('--delay-ms', type=float, required=True)
    args = parser.parse_args()
    if args.indexes < 1 or args.slots < 1 or args.delay_ms < 0:
        parser.error('indexes and slots must be positive; delay must be nonnegative')
    output = args.output.resolve()
    if output.is_relative_to(Path(__file__).resolve().parents[3]):
        parser.error('evidence must be outside the repository')
    output.mkdir(parents=True, exist_ok=False)
    args.work_dir.mkdir(parents=True, exist_ok=True)
    info = binary_info(args.binary.resolve())
    harness_revision = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=Path(__file__).resolve().parent, text=True).strip()
    (output / 'run.json').write_text(json.dumps({'build_info': info, 'harness_revision': harness_revision, 'indexes': args.indexes,
        'data_slots': args.slots, 'get_delay_ms': args.delay_ms, 'local_store': True}, indent=2) + '\n')

    class Measurement(Slice2Proof):
        def test_measure(self):
            # This is an observation budget, not the bounded performance test.
            budget = args.indexes * (args.slots + 3) * (args.delay_ms / 1000 + .02) * 2 + 120
            self.measurements['startup_replay'] = self.startup_replay(
                args.indexes, args.slots, args.delay_ms, startup_timeout=budget)

    cls = Measurement
    with local_store(uuid.uuid4().hex[:16], output) as store:
        cls.binary, cls.store, cls.profile = args.binary.resolve(), store, info['profile']
        cls.output, cls.work_dir, cls.measurements = output, args.work_dir.resolve(), {}
        cls.live_engines, cls.live_proxies = [], []
        cls.safety_stop, cls.preserved_cases = None, []
        try:
            with (output / 'tests.txt').open('w') as log:
                result = unittest.TextTestRunner(stream=log, verbosity=2).run(
                    unittest.TestSuite([cls('test_measure')]))
        finally:
            cls.close_all()
            (output / 'measurements.json').write_text(json.dumps(cls.measurements, indent=2) + '\n')
        print((output / 'tests.txt').read_text(), flush=True)
    return 0 if result.wasSuccessful() else 1


if __name__ == '__main__':
    raise SystemExit(main())
