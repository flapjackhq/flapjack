#!/usr/bin/env python3
"""Review/revision HTTP cases; local store by default, explicit S3 opt-in."""
import argparse
import contextlib
import os
import json
from pathlib import Path
import unittest
import uuid
from run import local_store, binary_info
from stores import S3Store
from review_proof import ReviewProof
from http_proof import Proof


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('binary', type=Path)
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--store', choices=['seaweedfs','s3'], default='seaweedfs')
    parser.add_argument('--work-dir', type=Path, default=Path('target/ha-review-work'))
    parser.add_argument('--tests', nargs='*')
    parser.add_argument('--baseline', action='store_true')
    parser.add_argument('--revision', action='store_true')
    parser.add_argument('--batch-limit', action='store_true')
    args = parser.parse_args()
    if args.output.resolve().is_relative_to(Path(__file__).resolve().parents[3]):
        raise ValueError("test evidence must be outside the repository")
    args.output.mkdir(parents=True, exist_ok=False)
    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    info = binary_info(args.binary.resolve(), require_release=True)
    (args.output / 'run.json').write_text(json.dumps({'build_info': info, 'store': args.store, 'work_dir': str(work)}, indent=2)+'\n')
    if args.store=='s3' and any(not os.environ.get(n) for n in ('HA_TEST_S3_BUCKET','HA_TEST_S3_REGION','HA_TEST_S3_PREFIX')):
        raise ValueError('explicit S3 mode requires bucket, region and prefix')
    with contextlib.ExitStack() as stack:
        if args.store=='s3':
            store=S3Store(uuid.uuid4().hex[:16]);stack.callback(store.close)
        else:
            store=stack.enter_context(local_store(uuid.uuid4().hex[:16],args.output))
        from revision_proof import RevisionProof
        cls = RevisionProof if args.revision else (Proof if args.baseline else ReviewProof)
        cls.binary, cls.store, cls.profile = args.binary.resolve(), store, info['profile']
        cls.output, cls.work_dir, cls.measurements = args.output.resolve(), work, {}
        cls.live_engines, cls.live_proxies = [], []
        names = args.tests or (['test_5_local_store_latency'] if args.baseline else [n for n in dir(cls) if n.startswith('test_revision_' if args.revision else 'test_review_') and n != 'test_review_single_write_latency'])
        suite = unittest.TestSuite([cls('test_measure_client_batch_deadline')]) if args.batch_limit else unittest.TestSuite(cls(n) for n in names)
        try:
            with (args.output / 'tests.txt').open('w') as log:
                result = unittest.TextTestRunner(stream=log, verbosity=2).run(suite)
        finally:
            cls.close_all()
            (args.output / 'measurements.json').write_text(json.dumps(cls.measurements, indent=2) + '\n')
            print((args.output / 'tests.txt').read_text())
        return 0 if result.wasSuccessful() else 1


if __name__ == '__main__':
    raise SystemExit(main())
