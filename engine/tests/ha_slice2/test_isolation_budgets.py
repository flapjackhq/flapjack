"""Exercise isolation fixture budgets and refusal assertions without an engine."""
import json
from pathlib import Path
import tempfile
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'ha_slice1'))
from startup_isolation_cases import StartupIsolationCases


class IsolationBudgetTests(unittest.TestCase):
    def exercise(self, cause, refusal=503, slow_success=True):
        class Fixture(StartupIsolationCases, unittest.TestCase):
            def runTest(self):
                pass
        fixture = Fixture()
        temporary = tempfile.TemporaryDirectory(prefix='isolation-budget-')
        self.addCleanup(temporary.cleanup)
        fixture.root = Path(temporary.name)
        folder = fixture.root/'data/docs'
        folder.mkdir(parents=True)
        (folder/'ha-log-state.json').write_text(json.dumps({'role': 'writer', 'cursor': {'slot': 0}}))
        fixture.identities = {'docs': 'fixture-only'}
        fixture.measurements = {}
        engines, rows, events = [], {}, []
        def engine(**options):
            current = SimpleNamespace(base='http://owned-local', env=options.get('extra_env', {}),
                                      process=SimpleNamespace(kill=Mock(), wait=Mock()))
            engines.append(current)
            return current
        fixture.engine = engine
        def batch(current, documents, tenant='docs'):
            document = documents[0]
            if document['objectID'] == 'unconfirmed':
                events.append('refusal')
                return refusal, b'fault response', {}
            # A legitimate commit can exceed a fixture-only acknowledgement
            # budget. The healthy phase must use the product's normal budget.
            if slow_success and 'FLAPJACK_HA_ACK_TIMEOUT_MS' in current.env:
                return 503, b'healthy commit exceeded the artificial fault budget', {}
            rows[tenant, document['objectID']] = document
            events.append(('accepted', tenant, document['objectID']))
            return 200, b'{"taskID":1}', {}
        fixture.batch = batch
        fixture.metadata_call = Mock(return_value={'taskID': 1})
        fixture.wait_settings_published = Mock()
        fixture.status = Mock(return_value={'state': 'needs_rebuild'})
        fixture.remote = Mock(return_value=(200, b'', {}))
        fixture.isolation_reads_refuse = Mock()
        fixture.stop_for_safety = Mock(side_effect=AssertionError('fake accepted record was lost'))
        def api(_base, path, *args, **kwargs):
            if path == '/1/keys':
                return {'keys': [{'value': 'fake-search', 'acl': ['search']}]}
            _, _, tenant, object_id = path.strip('/').split('/')
            return rows[tenant, object_id]
        def request(url, *args, **kwargs):
            if url.endswith('/second/kept'):
                return 200, json.dumps(rows['second', 'kept']).encode(), {}
            return 200, b'{"hits":[]}', {}
        with patch('startup_isolation_cases.api', side_effect=api), \
             patch('startup_isolation_cases.request', side_effect=request):
            fixture.isolation_loaded_hold(cause)
        fixture.isolation_reads_refuse.assert_called_once()
        self.assertIn(('accepted', 'second', 'after'), events)
        return engines, events

    def test_success_phases_keep_the_product_acknowledgement_budget(self):
        for cause in ('startup-catchup', 'uploader', 'disappeared-folder', 'fencing'):
            with self.subTest(cause=cause):
                self.exercise(cause)

    def test_uploader_case_still_fails_if_the_engine_answers_success(self):
        with self.assertRaisesRegex(AssertionError, '200 != 503'):
            self.exercise('uploader', refusal=200, slow_success=False)
