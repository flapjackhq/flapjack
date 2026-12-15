"""Slice 2 protocol checks and measurements through the engine HTTP API."""
import json
import re
import shutil
import random
import string
import concurrent.futures
import time
from pathlib import Path
from revision_proof import RevisionProof
from protocol_cases import ProtocolCases
from read_frontier_cases import ReadFrontierCases
from read_frontier_review3_cases import ReadFrontierReview3Cases
from admission_cases import AdmissionCases
from pipeline_cases import PipelineCases
from startup_isolation_cases import StartupIsolationCases
from startup_replay_cases import StartupReplayCases
from replica_view_cases import ReplicaViewCases
from replica_read_cases import ReplicaReadCases
from replace_stage_cases import ReplaceStageCases
from replace_commit_cases import ReplaceCommitCases
from replace_vector_cases import ReplaceVectorCases
from replace_job_cases import ReplaceJobCases
from move_back_cases import MoveBackCases
from end_check_cases import EndCheckCases
from registration_cases import RegistrationCases
from promotion_cases import PromotionCases
from snapshot_policy_cases import SnapshotPolicyCases
from reliability_cases import ReliabilityCases
from metadata_cases import MetadataCases
from second_copy_answer_cases import SecondCopyAnswerCases
from mutation_cases import MutationCases
from task_cases import TaskCases
from retirement_cases import RetirementCases
from retirement_barrier_probe import RetirementBarrierCases
from snapshot_stage_cases import SnapshotStageCases
from restore_integrity_cases import RestoreIntegrityCases
from language_cases import LanguageCases
from empty_metadata_cases import EmptyMetadataCases
from step1_probe import api, request


class SafetyStop(AssertionError):
    pass


class Slice2Proof(ReadFrontierReview3Cases, ReadFrontierCases, SecondCopyAnswerCases, StartupReplayCases, AdmissionCases, StartupIsolationCases, PipelineCases, RetirementBarrierCases, ReplaceVectorCases, ReplaceJobCases, ReplaceCommitCases, ReplaceStageCases, ReplicaReadCases, EmptyMetadataCases, ReplicaViewCases, RestoreIntegrityCases, SnapshotStageCases, LanguageCases, TaskCases, RetirementCases, MutationCases, MetadataCases, ReliabilityCases, SnapshotPolicyCases, PromotionCases, RegistrationCases, EndCheckCases, MoveBackCases, ProtocolCases, RevisionProof):

    safety_stop = None
    preserved_cases = []

    def stop_for_safety(self, condition, details):
        type(self).safety_stop = {'condition': condition, 'details': details, 'case': self._testMethodName,
                                  'folder': str(self.root), 'engine_pids': [e.process.pid for e in self.engines]}
        type(self).preserved_cases.append(self)
        (self.output/'STOP.json').write_text(json.dumps(type(self).safety_stop, indent=2)+'\n')
        self._outcome.result.stop()
        raise SafetyStop(condition + ': ' + json.dumps(details))

    def assert_acknowledged_documents(self, engine, expected):
        actual = self.contents(engine)
        missing = [key for key, value in expected.items() if key not in actual
                   or any(actual[key].get(field) != data for field, data in value.items())]
        if missing:
            self.stop_for_safety('accepted write lost', {'missing_count': len(missing), 'first_missing_ids': missing[:20]})
        return actual

    def restore_matches_acks(self, engine, expected):
        self.assert_acknowledged_documents(engine, expected)
        engine.process.kill(); engine.process.wait()
        shutil.rmtree(self.root/'data')
        return self.assert_acknowledged_documents(self.engine('fresh'), expected)

    def restore_equals_primary(self, engine):
        expected = self.contents(engine)
        actual = self.restore_matches_acks(engine, expected)
        self.assertEqual(actual, expected)

    def tearDown(self):
        if type(self).safety_stop is None:
            super().tearDown()

    def test_unconfigured_write_is_plain_refusal(self):
        engine = self.engine()
        statuses = {}
        for method, path, body in [
            ('PUT', '/1/indexes/unconfigured/one', {'value': 'refused'}),
            ('POST', '/1/indexes/unconfigured/batch', {'requests': [{'action': 'addObject', 'body': {'objectID': 'one'}}]}),
            ('POST', '/1/indexes/unconfigured', {'objectID': 'one'}),
            ('DELETE', '/1/indexes/unconfigured/one', None),
            ('POST', '/1/indexes/unconfigured/snapshot', {}),
        ]:
            status, raw, headers = request(engine.base + path, method, body)
            self.assertEqual(status, 403, raw.decode())
            if not path.endswith('/snapshot'):
                self.assertEqual(json.loads(raw), {'message': 'HA writes are not configured for this index', 'status': 403})
            certainty = {k.lower(): v for k,v in headers.items()}.get('x-flapjack-write-ambiguous')
            self.assertEqual(certainty, None if path.endswith('/snapshot') else 'false')
            self.assertNotIn('taskID', json.loads(raw))
            self.assertFalse((self.root/'data'/'unconfigured').exists())
            statuses[method + ' ' + path] = status
        self.measurements['plain_refusal'] = statuses

    def test_snapshot_trims_sealed_local_log_and_restart_keeps_every_write(self):
        config = {'FLAPJACK_HA_TEST_REPORT_OPLOG_SCAN': '1', 'RUST_LOG': 'warn,flapjack_http::ha_log=info,flapjack::index::oplog=info'}
        engine = self.engine(extra_env=config)
        docs = [{'objectID': f'row-{i}', 'padding': 'x'*45000} for i in range(280)]
        for start in range(0, len(docs), 40):
            status, raw, _ = self.batch(engine, docs[start:start+40])
            self.assertEqual(status, 200, raw.decode())
        folder = self.root/'data'/'docs'/'oplog'
        before = sum(p.stat().st_size for p in folder.glob('segment_*.jsonl'))
        self.assertGreater(before, 10*1024*1024)
        snapshot = api(engine.base, '/1/indexes/docs/snapshot', 'POST', {})
        deadline = time.monotonic()+10
        while sum(p.stat().st_size for p in folder.glob('segment_*.jsonl')) >= before and time.monotonic() < deadline:
            time.sleep(.02)
        after = sum(p.stat().st_size for p in folder.glob('segment_*.jsonl'))
        self.assertLess(after, before, 'published snapshot did not trim sealed segments')
        rows_remaining = sum(len(p.read_bytes().splitlines()) for p in folder.glob('segment_*.jsonl'))
        engine.process.kill(); engine.process.wait()
        restarted = self.engine(extra_env=config)
        expected = {d['objectID']: d for d in docs}
        self.assert_acknowledged_documents(restarted, expected)
        scans = [int(value) for value in re.findall(r'HA oplog scan completed[^\n]*rows=(\d+)', Path(restarted.log.name).read_text())]
        self.assertTrue(scans, 'reopen emitted no scan evidence')
        self.assertTrue(all(rows <= rows_remaining for rows in scans), 'reopen scanned retired rows')
        scan_rows = sum(scans)
        self.restore_matches_acks(restarted, expected)
        self.measurements['local_log_trim'] = {'bytes_before': before, 'bytes_after': after, 'rows_remaining_on_reopen': rows_remaining, 'rows_read_on_reopen': scan_rows, 'snapshot_source_seq': snapshot['source_seq'], 'missing_writes': 0}

    def test_low_threshold_multipart_snapshot_restores_exactly(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy, extra_env={'FLAPJACK_HA_TEST_MULTIPART_THRESHOLD_BYTES': '1'})
        docs = [{'objectID': f'multipart-{i}', 'value': f'value-{i}'} for i in range(40)]
        self.assertEqual(self.batch(engine, docs)[0], 200)
        snapshot = api(engine.base, '/1/indexes/docs/snapshot', 'POST', {})
        starts = [r for r in proxy.snapshot_requests if r['method'] == 'POST' and 'uploads' in r['path']]
        completions = [r for r in proxy.snapshot_requests if r['method'] == 'POST' and 'uploadId=' in r['path']]
        self.assertEqual(len(starts), 1, proxy.snapshot_requests)
        self.assertEqual(len(completions), 1, proxy.snapshot_requests)
        self.assertEqual(completions[0]['if_none_match'], '*')
        self.assertTrue(any(r['method']=='PUT' and 'partNumber=' in r['path'] for r in proxy.snapshot_requests))
        # The engine reports the actual transfer, not merely the configured threshold.
        self.assertEqual(snapshot.get('upload_mode'), 'multipart')
        self.restore_matches_acks(engine, {d['objectID']: d for d in docs})
        self.measurements['multipart_small'] = {'snapshot_bytes': snapshot['size_bytes'], 'upload_seconds': snapshot['snapshot_upload_ms']/1000, 'mode': snapshot['upload_mode']}

    def test_snapshot_honors_its_short_upload_budget(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy, extra_env={
            'FLAPJACK_REQUEST_TIMEOUT_SECS': '1',
            'FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS': '500',
            'RUST_LOG':'warn,flapjack::index::ha_log::snapshot_capture=info'})
        code,raw,_=self.batch(engine,[{'objectID':'budget','value':'accepted'}]);self.assertEqual(code,200,raw)
        self.wait_settings_published(engine,json.loads(raw)['taskID'])
        proxy.mode = 'snapshot_delay'
        started = time.monotonic()
        status, raw, headers = request(engine.base+'/1/indexes/docs/snapshot', 'POST', {})
        elapsed = time.monotonic()-started
        self.assertEqual(status, 500, raw.decode())
        self.assertLess(elapsed, 1.2, 'snapshot ignored its upload budget')
        self.assertNotIn('x-flapjack-write-ambiguous', {k.lower():v for k,v in headers.items()})
        text = Path(engine.log.name).read_text()
        window = float(re.findall(r'hold_ms=([0-9.]+)', text)[-1])/1000
        self.measurements['short_snapshot_timeout'] = {
            'snapshot_timeout_seconds': .5, 'elapsed_seconds': elapsed,
            'snapshot_hold_seconds': window, 'status': status}
        proxy.mode = 'normal'
        self.restore_matches_acks(engine, {'budget': {'value': 'accepted'}})

    def test_large_multipart_snapshot_restores_exactly(self):
        if not self.large_documents:
            self.skipTest('explicit --large-documents required; not part of the routine suite')
        from importlib.util import spec_from_file_location, module_from_spec
        spec=spec_from_file_location('slice2_large',Path(__file__).with_name('large.py'))
        large=module_from_spec(spec);spec.loader.exec_module(large)
        large.run(self,self.large_documents,self.large_document_bytes)

    def test_conditional_multipart_completions_have_one_winner(self):
        from importlib.util import spec_from_file_location, module_from_spec
        spec=spec_from_file_location('slice2_large',Path(__file__).with_name('large.py'))
        large=module_from_spec(spec);spec.loader.exec_module(large)
        large.completion_race(self)
