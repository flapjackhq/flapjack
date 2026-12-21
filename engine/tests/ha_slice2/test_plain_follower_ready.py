"""Plain replay must reach the published HA cursor before the faulted read."""
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ha_slice1'))
from pipeline_cases import PipelineCases


class PlainFollowerReadyTests(unittest.TestCase):
    def exercise(self, *, stalled=False, held=False, restoring=False, read_status=200):
        class Fixture(PipelineCases, unittest.TestCase):
            def runTest(self):
                pass

        with tempfile.TemporaryDirectory(prefix='plain-follower-ready-') as folder:
            case = Fixture()
            case.root = Path(folder)
            (case.root/'data/docs').mkdir(parents=True)
            vector = case.root/'plain-vector-follower/docs/vectors/stored.bin'
            vector.parent.mkdir(parents=True)
            vector.write_bytes(b'original vector bytes')
            engines = [SimpleNamespace(base='http://fixture-only/'+name, close=Mock())
                       for name in ('initial', 'writer', 'follower', 'fresh')]
            initial, writer, follower, fresh = engines
            case.vector_engine = Mock(side_effect=engines)
            case.vector_batch = Mock(return_value=(200, b'{"taskID":42}', {}))
            case.wait_document = Mock()
            case.vector_query = Mock(return_value={'hits': [{'objectID': 'vector-seed'}]})
            case.assert_acknowledged_documents = Mock()
            case.stop_for_safety = Mock(side_effect=AssertionError('accepted write lost'))
            case.measurements = {}
            clock, seen, object_reads = [0.], [], []
            statuses = [
                {'state': 'restoring', 'last_applied_slot': 16},
                {'state': 'following', 'last_applied_slot': 16},
                {'state': 'following', 'last_applied_slot': 17},
            ]

            def status(engine):
                if engine is writer:
                    return {'state': 'writer', 'last_applied_slot': 17}
                self.assertIs(engine, follower)
                value = ({'state': 'needs_rebuild', 'last_applied_slot': 16} if held else
                         {'state': 'restoring', 'last_applied_slot': 17} if restoring else
                         statuses[1] if stalled else statuses[min(len(seen), 2)])
                seen.append(value)
                return value

            def read(url, **kwargs):
                if url == writer.base+'/internal/ha/status?tenant_id=docs':
                    self.assertEqual(kwargs['timeout'], 10)
                    return 200, json.dumps(case.status(writer)).encode(), {}
                if url == follower.base+'/internal/ha/status?tenant_id=docs':
                    self.assertGreater(kwargs['timeout'], 0)
                    self.assertLessEqual(kwargs['timeout'], 10-clock[0])
                    return 200, json.dumps(status(follower)).encode(), {}
                object_reads.append(url)
                self.assertEqual(url, follower.base+'/1/indexes/docs/plain-replay')
                self.assertTrue(vector.is_dir(), 'read must keep the unreadable-vector fault active')
                ready = seen and seen[-1]['state'] == 'following' and seen[-1]['last_applied_slot'] >= 17
                code = read_status if ready else 503
                return code, json.dumps({'objectID': 'plain-replay'} if code == 200 else
                                        {'message': 'Index is temporarily unavailable', 'status': 503}).encode(), {}

            case.status = Mock(side_effect=status)
            with patch('pipeline_cases.api', return_value={}), \
                 patch('pipeline_cases.request', side_effect=read), \
                 patch('time.monotonic', side_effect=lambda: clock[0]), \
                 patch('time.sleep', side_effect=lambda seconds: clock.__setitem__(0, clock[0]+1)):
                try:
                    case.test_pipeline_plain_follower_replay_does_not_read_vector_files()
                finally:
                    self.assertEqual(vector.read_bytes(), b'original vector bytes')
                    self.assertLessEqual(clock[0], 10, 'readiness exceeded the existing bound')
                    self.assertEqual(len(object_reads), 0 if stalled or held or restoring else 1)
            self.assertEqual([s['last_applied_slot'] for s in seen], [16, 16, 17])
            case.status.assert_any_call(writer)
            self.assertEqual(case.measurements['plain_follower_vector_io']['status'], 200)
            self.assertTrue(case.measurements['plain_follower_vector_io']['bytesUnchanged'])
            self.assertTrue(case.measurements['plain_follower_vector_io']['freshRestoreContainsAcceptedRecordsAndVector'])
            self.assertEqual(case.assert_acknowledged_documents.call_count, 2)
            follower.close.assert_called_once()

    def test_read_waits_for_following_and_the_published_cursor(self):
        self.exercise()

    def test_stalled_cursor_expires_before_the_read_and_restores_vectors(self):
        with self.assertRaisesRegex(AssertionError, 'follower did not reach published slot'):
            self.exercise(stalled=True)

    def test_cursor_covered_but_restoring_is_not_ready(self):
        with self.assertRaisesRegex(AssertionError, 'follower did not reach published slot'):
            self.exercise(restoring=True)

    def test_rebuild_refusal_is_not_treated_as_replay_progress(self):
        with self.assertRaisesRegex(AssertionError, 'needs_rebuild'):
            self.exercise(held=True)

    def test_read_failure_after_ready_is_still_a_failure(self):
        with self.assertRaisesRegex(AssertionError, '503 != 200'):
            self.exercise(read_status=503)


if __name__ == '__main__':
    unittest.main()
