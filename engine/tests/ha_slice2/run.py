#!/usr/bin/env python3
"""Focused slice 2 HTTP checks; local store unless explicitly selected."""
import argparse
import contextlib
import json
from pathlib import Path
import sys
import time
import unittest
import uuid
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ha_slice1'))
from run import binary_info, local_store
from stores import S3Store
from proof import Slice2Proof
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from ha_shards import select_tests


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('binary', type=Path)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--work-dir', type=Path, required=True)
    parser.add_argument('--pipeline', action='store_true', help='opt every HA engine in this proof into the temporary two-stage path')
    parser.add_argument('--store', choices=('seaweedfs', 's3'), default='seaweedfs')
    parser.add_argument('--tests', nargs='+', help='default: the complete HA HTTP suite')
    parser.add_argument('--shard', help='run INDEX/COUNT of the complete ordered test list')
    parser.add_argument('--large-documents',type=int,default=0)
    parser.add_argument('--large-document-bytes',type=int,default=65536)
    args = parser.parse_args()
    from step1_probe import Engine
    Engine.ha_pipeline_for_tests = args.pipeline
    names = args.tests or unittest.defaultTestLoader.getTestCaseNames(Slice2Proof)
    try:
        names = select_tests(names, args.shard)
    except ValueError as error:
        parser.error(str(error))
    if not names:
        parser.error('shard selects no tests')
    if args.output.resolve().is_relative_to(Path(__file__).resolve().parents[3]):
        raise ValueError('evidence must be outside the repository')
    args.output.mkdir(parents=True, exist_ok=False)
    args.work_dir.mkdir(parents=True, exist_ok=True)
    info = binary_info(args.binary.resolve(), require_release=args.store == 's3')
    with contextlib.ExitStack() as stack:
        store = S3Store(uuid.uuid4().hex[:16]) if args.store == 's3' else stack.enter_context(local_store(uuid.uuid4().hex[:16], args.output))
        if args.store == 's3':
            stack.callback(store.close)
        cls = Slice2Proof
        cls.binary, cls.store, cls.profile = args.binary.resolve(), store, info['profile']
        cls.output, cls.work_dir, cls.measurements = args.output.resolve(), args.work_dir.resolve(), {}
        cls.live_engines, cls.live_proxies = [], []
        cls.large_documents, cls.large_document_bytes = args.large_documents, args.large_document_bytes
        cls.safety_stop, cls.preserved_cases = None, []
        (args.output / 'run.json').write_text(json.dumps({'build_info': info, 'store': args.store,
            'shard': args.shard, 'pipeline': args.pipeline, 'tests': names}, indent=2)+'\n')
        try:
            with (args.output / 'tests.txt').open('w') as log:
                result = unittest.TextTestRunner(stream=log, verbosity=2).run(unittest.TestSuite(cls(n) for n in names))
        finally:
            if cls.safety_stop is not None:
                print('SAFETY STOP: resources preserved; see STOP.json', flush=True)
                while True:
                    time.sleep(60)
            cls.close_all()
            (args.output / 'measurements.json').write_text(json.dumps(cls.measurements, indent=2)+'\n')
            print((args.output / 'tests.txt').read_text())
        return 0 if result.wasSuccessful() else 1


if __name__ == '__main__':
    raise SystemExit(main())
