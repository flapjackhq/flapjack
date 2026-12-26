"""Offline multipart proxy regressions; no provider chain or cloud calls."""
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch
from xml.etree import ElementTree as ET
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ha_slice1'))
from stores import S3Store
from http_proof import Proxy
from step1_probe import request
from test_engine_startup import EngineStartupTests
from test_empty_metadata_poll import MetadataPollTests
from test_startup_replay_fixtures import StartupReplayFixtureTest

from test_isolation_budgets import IsolationBudgetTests
from test_held_vector_waiter import HeldVectorWaiterTests
from test_plain_follower_ready import PlainFollowerReadyTests


class MetadataAdmissionSnapshotTests(unittest.TestCase):
    def exercise(self, admission_creates_journal=False, *, mutations=False):
        import contextlib
        import shutil
        import sqlite3
        import tempfile
        import threading
        from types import SimpleNamespace
        from metadata_cases import MetadataCases
        from mutation_cases import MutationCases
        from registration_cases import RegistrationCases

        class Fixture(MutationCases, MetadataCases, RegistrationCases, unittest.TestCase):
            def runTest(self):
                pass

        with tempfile.TemporaryDirectory(prefix='metadata-admission-snapshot-') as temp:
            fixture = Fixture()
            fixture.root = Path(temp)
            folder = fixture.root/'data/docs/version_store'
            folder.mkdir(parents=True)
            database = folder/'versions.sqlite3'
            journal = folder/'versions.sqlite3-journal'
            with contextlib.closing(sqlite3.connect(database)) as connection:
                connection.execute('CREATE TABLE finalized_write_tasks (task_id TEXT PRIMARY KEY NOT NULL)')
            begin, writing, finish, loaded, sample = (threading.Event() for _ in range(5))
            artifact = folder.parent/'write_backpressure_pause.json'
            errors = []

            def reconcile():
                try:
                    self.assertTrue(begin.wait(2), 'cold load was never scheduled')
                    with contextlib.closing(sqlite3.connect(database)) as connection:
                        connection.execute('BEGIN IMMEDIATE')
                        connection.execute('DELETE FROM finalized_write_tasks')
                        self.assertTrue(journal.exists(), 'fixture needs a real SQLite journal')
                        writing.set()
                        self.assertTrue(finish.wait(2), 'cold load transaction was not released')
                        connection.commit()
                    loaded.set()
                    self.assertTrue(sample.wait(2), 'first idle observation was not joined')
                    artifact.write_text(json.dumps({'observations': [{'sampled_at_ms': __import__('time').time()*1000}]}))
                except BaseException as error:
                    errors.append(error)
                    writing.set()

            worker = threading.Thread(target=reconcile)
            worker.start()
            engine = SimpleNamespace(base='http://fixture-only')
            fixture.engine = Mock(return_value=engine)

            def scheduled():
                begin.set()
                self.assertTrue(writing.wait(2), 'cold load transaction did not start')
                if errors:
                    raise errors[0]

            def load(_base, _path, _method, body):
                self.assertEqual(body, {'query': '', 'hitsPerPage': 0})
                scheduled()
                finish.set()
                self.assertTrue(loaded.wait(2), 'cold load connection is still open')
                if errors:
                    raise errors[0]
                self.assertFalse(journal.exists(), 'committed cold load left a journal')
                return {'nbHits': 0}

            def observe():
                sample.set()
                worker.join(2)
                self.assertFalse(worker.is_alive(), 'first idle observation did not finish')
                if errors:
                    raise errors[0]

            read_text = Path.read_text
            def read_observation(path, *args, **kwargs):
                if path == artifact:
                    observe()
                return read_text(path, *args, **kwargs)

            def refused(*args):
                # Without either join, unrelated initialization overlaps the
                # before/after pair; the admission itself still writes nothing.
                scheduled()
                if loaded.is_set():
                    observe()
                if admission_creates_journal and folder.is_dir():
                    journal.write_bytes(b'admission must not create this file')
                if mutations:
                    _url, _method, body = args
                    delete = isinstance(body, dict) and body.get('requests', [{}])[0].get('action') == 'delete'
                    status = 400 if delete else 503 if folder.exists() else 403
                    message = ("Batch action 'delete' deletes an index and is not supported; use DELETE /1/indexes/{indexName}"
                               if delete else 'not admitted')
                    return status, json.dumps({'message': message}).encode(), {}
                return 503, b'not admitted', {}

            def retire(_engine):
                shutil.rmtree(fixture.root/'data/docs')
                return 200, b'{}', {}

            # HA readiness can already be true while warm-up opens a cold index.
            fixture.registered_status = Mock(return_value={'state': 'following', 'end_confirmed_at_ms': 1})
            fixture.remove_registration = retire
            try:
                with patch('metadata_cases.request', side_effect=refused), \
                     patch('mutation_cases.request', side_effect=refused), \
                     patch('metadata_cases.api', side_effect=load), \
                     patch.object(Path, 'read_text', read_observation):
                    if mutations:
                        fixture.test_ha_new_document_mutations_refuse_follower_and_retired_without_effect()
                    else:
                        fixture.test_ha_metadata_follower_and_retired_admission_creates_no_files()
            finally:
                begin.set()
                finish.set()
                sample.set()
                worker.join(2)
                self.assertFalse(worker.is_alive(), 'fixture leaked its SQLite writer')
            if errors:
                raise errors[0]

    def test_snapshot_waits_for_background_index_load_to_finish(self):
        self.exercise()

    def test_journal_created_by_refused_admission_is_still_a_failure(self):
        with self.assertRaisesRegex(AssertionError, 'versions.sqlite3-journal'):
            self.exercise(admission_creates_journal=True)

    def test_document_snapshot_waits_for_background_index_load_to_finish(self):
        self.exercise(mutations=True)

    def test_document_admission_journal_is_still_a_failure(self):
        with self.assertRaisesRegex(AssertionError, 'versions.sqlite3-journal'):
            self.exercise(admission_creates_journal=True, mutations=True)

    def test_snapshot_refuses_malformed_expired_and_future_observations(self):
        import tempfile
        from metadata_cases import MetadataCases

        class Fixture(MetadataCases, unittest.TestCase):
            def runTest(self):
                pass

        with tempfile.TemporaryDirectory(prefix='metadata-observation-boundary-') as temp:
            fixture = Fixture()
            fixture.root = Path(temp)
            artifact = fixture.root/'data/docs/write_backpressure_pause.json'
            artifact.parent.mkdir(parents=True)
            for payload, error in [('{', json.JSONDecodeError),
                    (json.dumps({'observations': [{'sampled_at_ms': 0}]}), AssertionError),
                    (json.dumps({'observations': [{'sampled_at_ms': 5001}]}), AssertionError)]:
                with self.subTest(payload=payload):
                    artifact.write_text(payload)
                    with patch('metadata_cases.api', return_value={'nbHits': 0}), \
                         patch('metadata_cases.time.time', return_value=5), \
                         patch('metadata_cases.time.monotonic', side_effect=[0, 11]), \
                         self.assertRaises(error):
                        fixture.wait_metadata_snapshot_ready(type('Engine', (), {'base': 'http://fixture-only'})())


class MutationPublicationTests(unittest.TestCase):
    def test_token_deletion_event_files_rejects_missing_or_wrong_root(self):
        import tempfile
        from mutation_cases import MutationCases

        class Fixture(MutationCases, unittest.TestCase):
            def runTest(self):
                pass

        with tempfile.TemporaryDirectory(prefix='token-snapshot-') as folder:
            correct = Path(folder)/'analytics/customer/events'
            correct.mkdir(parents=True)
            (correct/'events.parquet').write_bytes(b'PAR1seeded event bytesPAR1')
            wrong = correct.with_name('event')
            wrong.mkdir()
            (wrong/'unrelated.parquet').write_bytes(b'PAR1wrong rootPAR1')
            for root in [correct.parent/'missing/events', wrong]:
                with self.subTest(root=root), self.assertRaisesRegex(AssertionError, 'event snapshot root'):
                    Fixture().token_deletion_event_files(root)
            self.assertEqual(Fixture().token_deletion_event_files(correct),
                             {'events.parquet': b'PAR1seeded event bytesPAR1'})

    def test_token_deletion_event_files_rejects_empty_folder(self):
        import tempfile
        from mutation_cases import MutationCases

        class Fixture(MutationCases, unittest.TestCase):
            def runTest(self):
                pass

        with tempfile.TemporaryDirectory(prefix='token-snapshot-') as folder:
            root = Path(folder)/'analytics/_fj_index_deletion_quarantine/customer/events'
            root.mkdir(parents=True)
            for added in [None, 'unrelated.txt', 'empty.parquet']:
                if added:
                    (root/added).write_bytes(b'' if added.endswith('.parquet') else b'not an event')
                with self.subTest(added=added), self.assertRaisesRegex(AssertionError, 'event snapshot has no nonempty Parquet file'):
                    Fixture().token_deletion_event_files(root)
            (root/'events.parquet').write_bytes(b'PAR1seeded event bytesPAR1')
            self.assertEqual(Fixture().token_deletion_event_files(root)['events.parquet'], b'PAR1seeded event bytesPAR1')

    def test_token_deletion_isolation_rejects_foreign_and_remote_observation_faults(self):
        from copy import deepcopy
        from mutation_cases import MutationCases

        class Fixture(MutationCases, unittest.TestCase):
            def runTest(self):
                pass

        fixture = Fixture()
        target, foreign = 'customer_events', 'other_customer_events'
        state = {folder: {index: {'events': {'target-event': 1, 'second-target-event': 1, 'neighbor-event': 1},
                                  'files': {'events/hour.parquet': b'original event bytes'}}
                          for index in [target, foreign]} for folder in ['data', 'follower']}
        for selected, event in [('data', 'target-event'), ('follower', 'second-target-event')]:
            for operation in ['Check', 'Apply']:
                before, after = deepcopy(state), deepcopy(state)
                changed = selected if operation == 'Apply' else None
                if changed:
                    del after[changed][target]['events'][event]
                    after[changed][target]['files']['events/hour.parquet'] = b'only selected token removed'
                fixture.assert_token_deletion_isolation(before, after, foreign, changed)
                for folder in before:
                    for index in [foreign, target]:
                        if index == target and folder == changed:
                            continue
                        role = 'other-customer' if index == foreign else ('untouched-node' if changed else 'pair')
                        for field, label in [('events', 'events'), ('files', 'event files')]:
                            damaged = deepcopy(after)
                            if field == 'events':
                                del damaged[folder][index][field][event]
                            else:
                                damaged[folder][index][field]['events/hour.parquet'] += b'changed receipt or token'
                            with self.subTest(node=selected, operation=operation, folder=folder, index=index, field=field):
                                with self.assertRaisesRegex(AssertionError, f'valid {operation} changed {role} {label} on {folder}'):
                                    fixture.assert_token_deletion_isolation(before, damaged, foreign, changed)
                state = after

    def test_token_deletion_observation_preserves_plain_and_json_looking_hit_ids(self):
        from mutation_cases import MutationCases
        from types import SimpleNamespace

        class Fixture(MutationCases, unittest.TestCase):
            def runTest(self):
                pass

        node = SimpleNamespace(base='http://fixture-only')
        hits = [{'hit': 'target-event', 'count': 1}, {'hit': '["literal-id"]', 'count': 2}]
        with patch('mutation_cases.api', return_value={'hits': hits}) as observed:
            self.assertEqual(Fixture().token_deletion_event_counts(node, 'customer_events'),
                             {'target-event': 1, '["literal-id"]': 2})
        observed.assert_called_once_with(node.base, '/2/hits?index=customer_events')

    def test_successful_delete_query_publishes_before_reading_primary_or_restore(self):
        from mutation_cases import MutationCases
        from types import SimpleNamespace

        class Fixture(MutationCases, unittest.TestCase):
            def runTest(self):
                pass

        fixture = Fixture()
        writer, fresh = SimpleNamespace(base='http://writer'), SimpleNamespace(base='http://fresh')
        fixture.engine = Mock(side_effect=[writer, fresh])
        before = {name: {'objectID': name, 'brand': 'pine' if name == 'pine' else 'oak'}
                  for name in ['oak-0', 'oak-1', 'oak-2', 'pine']}
        fixture.batch = Mock(side_effect=[(200, b'{"taskID":1}', {}), (200, b'{"taskID":3}', {})])
        fixture.metadata_call = Mock(return_value={'taskID': 2})
        pending, reads, deleted = set(), [], []

        def published(engine, task):
            pending.discard(task)
            if task == 4:
                deleted.append(True)

        def contents(engine):
            self.assertFalse(pending, 'fixture read before successful delete was published')
            reads.append(engine.base)
            return {key: value for key, value in before.items() if key != 'pine'} if deleted else before

        def delete(url, method, body):
            if body['filters'] == 'brand:oak':
                return 409, b'{"message":"This operation is not available on a high-availability index"}', {}
            pending.add(4)
            return 200, b'{"taskID":4}', {}

        fixture.wait_settings_published = Mock(side_effect=published)
        fixture.contents = contents
        with patch('mutation_cases.api', return_value={'nbHits': 3}), patch('mutation_cases.request', side_effect=delete):
            fixture.delete_query_refuses_above_match_limit('1')
        self.assertEqual(reads, [writer.base, writer.base, writer.base, fresh.base])
        fixture.wait_settings_published.assert_any_call(writer, 4)


class ProtocolPublicationTests(unittest.TestCase):
    def test_pending_takeover_publishes_new_write_before_primary_restore_comparison(self):
        from protocol_cases import ProtocolCases
        from types import SimpleNamespace
        import tempfile

        class Fixture(ProtocolCases, unittest.TestCase):
            def runTest(self):
                pass

        with tempfile.TemporaryDirectory(prefix='takeover-publication-control-') as temp:
            fixture = Fixture()
            fixture.root = Path(temp)
            pending = {'record_type': 'takeover', 'slot': 1}
            wire = json.dumps(pending).encode()
            journal = {'pending_wire': wire.decode(), 'own_writer_id': 'writer'}
            journal_path = fixture.root / 'data/docs/ha-log-state.json'
            journal_path.parent.mkdir(parents=True)
            journal_path.write_text(json.dumps(journal))
            proxy = SimpleNamespace(takeovers=[], read_error=False)
            fixture.proxy = lambda: proxy
            first = SimpleNamespace(process=Mock())
            resumed = SimpleNamespace(process=Mock())
            attempt = {'body': wire, 'conditional': '*', 'journal_matches': True, 'path': '/slot/1'}
            engines, events, unpublished = [], [], set()

            def engine(*args, **kwargs):
                engines.append(True)
                if len(engines) == 2:
                    self.assertFalse(proxy.read_error)
                    self.assertEqual(proxy.takeover_mode, 'normal')
                    proxy.takeovers.append(attempt.copy())
                    return resumed
                return first

            def promote(current, number):
                proxy.takeovers.append(attempt.copy())
                proxy.before_log_put('/slot/1', wire)
                return 503, b'uncertain takeover', {}

            def logs(**kwargs):
                self.assertTrue(kwargs['include_takeovers'])
                events.append('wire-and-slot-checked')
                return [pending]

            def batch(current, documents):
                if documents[0]['objectID'] == 'not-admitted':
                    return 503, b'refused', {}
                self.assertIs(current, resumed)
                self.assertEqual(events, ['wire-and-slot-checked'])
                unpublished.add(77)
                return 200, b'{"taskID":77}', {}

            def published(current, task):
                self.assertIs(current, resumed)
                self.assertEqual(task, 77)
                unpublished.remove(task)
                events.append('published')

            def restore(current):
                self.assertIs(current, resumed)
                self.assertFalse(unpublished, 'primary was captured before the new write published')
                events.append('restore')

            fixture.engine, fixture.promote, fixture.logs, fixture.batch = engine, promote, logs, batch
            fixture.status = Mock(return_value={'role':'writer','promotion_number':1,'own_writer_id':'writer'})
            fixture.wait_settings_published = Mock(side_effect=published)
            fixture.restore_equals_primary = Mock(side_effect=restore)
            with patch('protocol_cases.time.sleep'):
                fixture.test_pending_takeover_restart_resends_same_wire_and_slot_after_404()
            self.assertEqual(events, ['wire-and-slot-checked', 'published', 'restore'])
            first.process.kill.assert_called_once()
            first.process.wait.assert_called_once()
            fixture.restore_equals_primary.assert_called_once_with(resumed)


class BatchBoundaryTests(unittest.TestCase):
    def ack_timeout_fixture(self, publication_failure=False, recovery_status=503, recovery_publication_failure=False):
        from admission_cases import AdmissionCases
        from types import SimpleNamespace
        import tempfile
        class Fixture(AdmissionCases, unittest.TestCase):
            def runTest(self): pass
        fixture=Fixture();temp=tempfile.TemporaryDirectory(prefix='ack-sentinel-control-');self.addCleanup(temp.cleanup)
        fixture.root=Path(temp.name);engines=[];events=[]
        def engine(**kwargs):
            current=SimpleNamespace(base='http://owned-'+str(len(engines)),env=kwargs.get('extra_env',{}))
            current.close=Mock(side_effect=lambda:events.append(('close',current.base)))
            engines.append(current);return current
        fixture.engine=engine
        def batch(current,documents):
            name=documents[0]['objectID'];events.append(('write',name,current.base))
            if name=='timed-out':
                self.assertEqual(current.env['FLAPJACK_HA_ACK_TIMEOUT_MS'],'500')
                self.assertTrue((fixture.root/'header-hold-uploader').exists())
                return 503,b'held',{'X-Flapjack-Write-Ambiguous':'true'}
            if name=='recovery':
                self.assertEqual(len(engines),2)
                self.assertEqual(current.env.get('FLAPJACK_HA_ACK_TIMEOUT_MS'),'500')
                return recovery_status,json.dumps({'taskID':3}).encode(),{'X-Flapjack-Write-Ambiguous':'true'}
            if current.env.get('FLAPJACK_HA_ACK_TIMEOUT_MS')=='500':
                return 503,b'healthy native commit exceeds the artificial fault budget',{}
            return 200,json.dumps({'taskID':1 if name=='seed' else 4}).encode(),{}
        fixture.batch=batch
        reads=[]
        def committed_rows():
            reads.append(True)
            if len(reads)==1:return []
            rows=[{'payload':{'objectID':'timed-out','_flapjack_ha_task':{'number':2}}}]
            if any(event[:2]==('write','recovery') for event in events):rows.append({'payload':{'objectID':'recovery','_flapjack_ha_task':{'number':3}}})
            return rows
        fixture.committed_rows=committed_rows
        def published(current,task):
            events.append(('published',task,current.base))
            if task in (2,3):
                self.assertFalse((fixture.root/'header-hold-uploader').exists())
                self.assertEqual(len(engines),2,'must observe original-process recovery before restarting')
                if task==2 and publication_failure:raise AssertionError('held task never published')
                if task==3 and recovery_publication_failure:raise AssertionError('new recovery write never published')
        fixture.wait_settings_published=published
        fixture.restore_matches_acks=Mock()
        return fixture,engines,events

    def test_ack_timeout_recovery_checkpoint_precedes_normal_sentinel(self):
        for status in (200,503):
            with self.subTest(recovery_status=status):
                fixture,engines,events=self.ack_timeout_fixture(recovery_status=status)
                fixture.test_ha_acknowledgement_timeout_keeps_ambiguous_true()
                self.assertEqual(len(engines),3)
                self.assertNotIn('FLAPJACK_HA_ACK_TIMEOUT_MS',engines[2].env)
                self.assertLess(events.index(('published',1,engines[0].base)),events.index(('close',engines[0].base)))
                for task in (2,3):self.assertLess(events.index(('published',task,engines[1].base)),events.index(('close',engines[1].base)))
                self.assertIn(('write','recovery',engines[1].base),events)
                self.assertIn(('published',4,engines[2].base),events)
                fixture.restore_matches_acks.assert_called_once_with(engines[2],{'seed':{'marker':'accepted'},'timed-out':{'marker':'whole'},'recovery':{'marker':'accepted'},'sentinel':{'marker':'accepted'}})

    def test_new_write_on_original_process_must_publish_before_restart(self):
        fixture,engines,events=self.ack_timeout_fixture(recovery_publication_failure=True)
        with self.assertRaisesRegex(AssertionError,'new recovery write never published'):
            fixture.test_ha_acknowledgement_timeout_keeps_ambiguous_true()
        self.assertEqual(len(engines),2)
        engines[1].close.assert_not_called()
        self.assertFalse(any(event[:2]==('write','sentinel') for event in events))
        fixture.restore_matches_acks.assert_not_called()

    def test_unpublished_ambiguous_task_cannot_be_hidden_by_a_restart(self):
        fixture,engines,events=self.ack_timeout_fixture(publication_failure=True)
        with self.assertRaisesRegex(AssertionError,'held task never published'):
            fixture.test_ha_acknowledgement_timeout_keeps_ambiguous_true()
        self.assertEqual(len(engines),2)
        engines[1].close.assert_not_called()
        self.assertFalse(any(event[:2]==('write','sentinel') for event in events))
        fixture.restore_matches_acks.assert_not_called()

    def test_parked_publication_refusal_checks_commit_before_releasing_cleanup(self):
        import concurrent.futures
        import tempfile
        from types import SimpleNamespace
        from replace_vector_cases import ReplaceVectorCases

        class Fixture(ReplaceVectorCases, unittest.TestCase):
            def runTest(self):
                pass

        with tempfile.TemporaryDirectory(prefix='parked-publication-control-') as folder:
            fixture = Fixture()
            fixture.root = Path(folder)
            fixture.measurements = {}
            writer = SimpleNamespace(base='http://owned-fixture')
            provider = SimpleNamespace(allow_documents=True)
            fixture.vector_setup = Mock(return_value=(writer, provider, []))
            fixture.vector_stage = Mock(return_value=(200, b'{}', {}))
            fixture.replace_commit_call = Mock()
            fixture.cache_checkpoint = Mock()
            fixture.cache_failure_fresh_restore = Mock()
            late_release = fixture.root / 'cache-late-cleanup.release'
            commit = Mock()
            # Match the CI failure: once the fixture releases uncertainty cleanup,
            # the native error can finish before the HTTP acknowledgement deadline.
            commit.result.side_effect = lambda **_: (500 if late_release.exists() else 503, b'{}', {})
            query = Mock()
            query.result.return_value = (503, b'{"message":"held"}', {'retry-after': '1'})
            executor = Mock()
            executor.submit.side_effect = [commit, query]
            with patch.object(concurrent.futures, 'ThreadPoolExecutor') as pool:
                pool.return_value.__enter__.return_value = executor
                fixture.test_ha_failed_vector_publication_releases_parked_reader_with_503()
            commit.result.assert_called_once_with(timeout=20)
            query.result.assert_called_once_with(timeout=10)
            fixture.cache_failure_fresh_restore.assert_called_once_with(writer)
            self.assertTrue(late_release.exists(), 'cleanup gate must still be released in finally')
            self.assertEqual(fixture.measurements['parked_vector_failure']['status'], 503)

    def test_zero_row_fault_budget_excludes_seed_and_recovery_waits_for_local_tail(self):
        from types import SimpleNamespace
        import tempfile, shutil
        from task_cases import TaskCases
        class Fixture(TaskCases, unittest.TestCase):
            def runTest(self): pass
        for slow_seed in (True, False):
            with self.subTest(slow_seed=slow_seed):
                fixture=Fixture();proxy=SimpleNamespace(mode='normal')
                fixture.root=Path(tempfile.mkdtemp(prefix='zero-row-control-'))
                self.addCleanup(shutil.rmtree,fixture.root)
                local=fixture.root/'data/docs/committed_seq';local.parent.mkdir(parents=True);local.write_text('1')
                fixture.proxy=Mock(return_value=proxy)
                engines=[]
                def engine(**kwargs):
                    current=SimpleNamespace(base='http://owned-'+str(len(engines)),env=kwargs.get('extra_env',{}),close=Mock())
                    if not engines:
                        current.close.side_effect=lambda: fixture.wait_settings_published.assert_called_once_with(current,1)
                    engines.append(current);return current
                fixture.engine=engine
                def batch(current,documents):
                    self.assertEqual(documents,[{'objectID':'seed','marker':'kept'}])
                    if slow_seed and current.env.get('FLAPJACK_HA_ACK_TIMEOUT_MS')=='500':
                        return 503,b'controlled normal seed needs more than fault budget',{}
                    return 200,b'{"taskID":1}',{}
                fixture.batch=batch
                fixture.wait_settings_published=Mock()
                fixture.assert_acknowledged_documents=Mock()
                fixture.committed_rows=Mock(return_value=[{'seq':1}])
                state={'source_seq':1,'applied_seq':2}
                observations=[]
                def status(current):
                    observations.append(current)
                    if len(observations)>=3:state['source_seq']=2
                    return dict(state)
                fixture.status=status
                fault_requests=[]
                def request(url,method='GET',body=None):
                    current=engines[-1]
                    self.assertEqual(current.env.get('FLAPJACK_HA_ACK_TIMEOUT_MS'),'500')
                    self.assertTrue(url.startswith(current.base+'/'))
                    if method=='DELETE':
                        self.assertEqual(proxy.mode,'interrupt')
                        local.write_text('2')
                        fault_requests.append('delete');return 503,b'unconfirmed',{}
                    if method=='GET':return 404,b'missing local row',{}
                    self.assertEqual(body,{'requests':[]})
                    if proxy.mode=='interrupt':
                        fault_requests.append('empty');return 503,b'unconfirmed',{}
                    return (200,b'{"taskID":2}',{}) if state['source_seq']==2 else (503,b'earlier local row still unconfirmed',{})
                with patch('task_cases.request',side_effect=request):
                    fixture.test_zero_row_confirmation_waits_for_earlier_local_rows()
                self.assertEqual(len(engines),2)
                self.assertNotIn('FLAPJACK_HA_ACK_TIMEOUT_MS',engines[0].env)
                engines[0].close.assert_called_once()
                self.assertEqual(fault_requests,['delete','empty'])
                fixture.committed_rows.assert_not_called()
                fixture.assert_acknowledged_documents.assert_called_once_with(engines[1],{'seed':{'marker':'kept'}})
                self.assertEqual(len(observations),3)
                self.assertEqual(fixture.wait_settings_published.call_args_list,[unittest.mock.call(engines[0],1),unittest.mock.call(engines[1],2)])

    def test_split_prefix_engines_enable_existing_phase_trace(self):
        from task_cases import TaskCases
        fixture = Mock()
        calls = []
        class EnginesReady(Exception):
            pass
        def engine(*args, **kwargs):
            calls.append(kwargs)
            if len(calls) == 2:
                raise EnginesReady()
            return Mock()
        fixture.engine = engine
        with self.assertRaises(EnginesReady):
            TaskCases.test_ha_task_split_across_log_objects_is_not_published_from_a_prefix(fixture)
        self.assertEqual(len(calls), 2)
        for call in calls:
            self.assertIn('flapjack_write_timing=debug', call['extra_env']['RUST_LOG'])
            self.assertEqual(call['extra_env']['FLAPJACK_LOG_FORMAT'], 'json')

    def test_prefix_stack_capture_is_bounded_and_omits_arguments(self):
        import tempfile
        from types import SimpleNamespace
        from task_cases import capture_prefix_follower_stack
        with tempfile.TemporaryDirectory() as folder:
            fixture = SimpleNamespace(output=Path(folder), _testMethodName='prefix')
            follower = SimpleNamespace(process=Mock(pid=12345))
            follower.process.poll.return_value = None
            with patch('task_cases.shutil.which', side_effect=lambda name: '/usr/bin/' + name), \
                 patch('task_cases.subprocess.run') as run:
                capture_prefix_follower_stack(fixture, follower)
            args, kwargs = run.call_args
            self.assertEqual(args[0][-2:], ['-p', '12345'])
            self.assertIn('set print frame-arguments none', args[0])
            self.assertIn('set debuginfod enabled off', args[0])
            self.assertIn('thread apply all bt 32', args[0])
            self.assertEqual(kwargs['timeout'], 5)
            self.assertFalse(kwargs['check'])
            with patch('task_cases.shutil.which', return_value=None), \
                 patch('task_cases.subprocess.run') as absent:
                capture_prefix_follower_stack(fixture, follower)
            absent.assert_not_called()
            self.assertIn('unavailable', (Path(folder)/'prefix'/'follower-stack.txt').read_text())

    def test_debugger_protects_initial_frame_before_target_attachment(self):
        import shutil, tempfile
        from types import SimpleNamespace
        from task_cases import capture_prefix_follower_stack
        timeout=shutil.which('timeout') or shutil.which('gtimeout')
        if not timeout:
            self.skipTest('GNU timeout is required for the executing startup control')
        with tempfile.TemporaryDirectory() as folder:
            root=Path(folder)
            debugger=root/'gdb'
            debugger.write_text('#!'+sys.executable+'\n'+r'''
import sys
args=sys.argv[1:]
early=[value for flag,value in zip(args,args[1:]) if flag=='-iex']
# GDB initializes, loads/attaches the inferior, then executes ordinary -ex.
for setting,marker in [
    ('set print frame-arguments none','fixture-initial-frame-argument'),
    ('set print entry-values no','fixture-initial-frame-entry'),
    ('set debuginfod enabled off','fixture-remote-symbol-request'),
    ('set auto-load off','fixture-autoload')]:
    if setting not in early: print(marker)
print('bounded-backtrace')
''')
            debugger.chmod(0o700)
            fixture=SimpleNamespace(output=root,_testMethodName='prefix')
            follower=SimpleNamespace(process=Mock(pid=12345))
            follower.process.poll.return_value=None
            paths={'gdb':str(debugger),'timeout':timeout}
            with patch('task_cases.shutil.which',side_effect=paths.get):
                capture_prefix_follower_stack(fixture,follower)
            captured=(root/'prefix'/'follower-stack.txt').read_text()
            self.assertIn('bounded-backtrace',captured,'the debugger must actually run')
            for marker in ['fixture-initial-frame-argument','fixture-initial-frame-entry',
                           'fixture-remote-symbol-request','fixture-autoload']:
                with self.subTest(marker=marker):
                    self.assertNotIn(marker,captured)

    def test_stack_deadline_kills_debugger_behind_a_monitor(self):
        import os, shutil, signal, subprocess, tempfile, time
        from types import SimpleNamespace
        from task_cases import capture_prefix_follower_stack
        timeout=shutil.which('timeout') or shutil.which('gtimeout')
        if not timeout:
            self.skipTest('GNU timeout is required for the executing debugger cleanup control')
        with tempfile.TemporaryDirectory() as folder:
            root=Path(folder)
            debugger=root/'gdb'
            pid_file=root/'debugger.pid'
            debugger.write_text('#!'+sys.executable+'\n'+
                'import os,signal,time\n'+
                'from pathlib import Path\n'+
                'signal.signal(signal.SIGTERM,signal.SIG_IGN)\n'+
                'Path('+repr(str(pid_file))+').write_text(str(os.getpid()))\n'+
                'time.sleep(60)\n')
            debugger.chmod(0o700)
            monitor=root/'sudo'
            monitor.write_text('#!'+sys.executable+'\n'+
                'import subprocess,sys\n'+
                'raise SystemExit(subprocess.Popen(sys.argv[2:],start_new_session=True).wait())\n')
            monitor.chmod(0o700)
            paths={'gdb':str(debugger),'timeout':timeout,'sudo':str(monitor)}
            fixture=SimpleNamespace(output=root,_testMethodName='prefix')
            follower=SimpleNamespace(process=Mock(pid=12345))
            follower.process.poll.return_value=None
            try:
                with patch('task_cases.shutil.which',side_effect=paths.get), \
                     patch('task_cases.sys.platform','linux'),patch('task_cases.os.geteuid',return_value=1000):
                    capture_prefix_follower_stack(fixture,follower)
                self.assertTrue(pid_file.exists(),'the actual monitored debugger must have started')
                pid=int(pid_file.read_text())
                state=subprocess.run(['ps','-p',str(pid),'-o','stat='],capture_output=True,text=True).stdout.strip()
                self.assertTrue(not state or state.startswith('Z'), 'debugger survived the inner deadline: '+state)
            finally:
                if pid_file.exists():
                    try:os.kill(int(pid_file.read_text()),signal.SIGKILL)
                    except ProcessLookupError:pass

    def test_split_prefix_waits_for_an_observed_first_object_row(self):
        from types import SimpleNamespace
        from task_cases import TaskCases
        class PrefixObserved(Exception):
            pass
        class ReadyEvent:
            def __init__(self): self.released=False
            def wait(self, timeout): return True
            def set(self): self.released=True
        class Fixture(TaskCases, unittest.TestCase):
            def runTest(self): pass
        # The HTTP batch collector drains a HashMap, so requested row-0 may
        # belong to the deliberately held second log object.
        for first_id in ('row-199', 'row-0'):
            with self.subTest(first_id=first_id):
                fixture=Fixture()
                fixture.proxy=Mock()
                writer,follower=Mock(),Mock()
                fixture.engine=Mock(side_effect=[writer,follower])
                fixture.store=SimpleNamespace(request=Mock(return_value=(200,b'',{})))
                entered,release=ReadyEvent(),ReadyEvent()
                def batch(engine,documents):
                    self.assertIs(engine,writer)
                    self.assertEqual(len(documents),200)
                    first=next(row for row in documents if row['objectID']==first_id)
                    fixture.store.request('/log/1','PUT',json.dumps({'record_type':'batch','entries':[
                        {'payload':{'objectID':first_id,'body':first,
                                    '_flapjack_ha_task':{'ordinal':0,'number':42}}}]}))
                    fixture.store.request('/log/2','PUT',json.dumps({'record_type':'batch','entries':[
                        {'payload':{'_flapjack_ha_task':{'ordinal':1,'number':42}}}]}))
                    return 503,b'not confirmed',{}
                def wait_document(engine,object_id,expected):
                    self.assertIs(engine,follower)
                    self.assertEqual(object_id,first_id,
                                     'must observe a row actually present in the persisted prefix')
                    self.assertEqual(expected,{'objectID':first_id,'padding':'x'*45000})
                    raise PrefixObserved()
                fixture.batch=batch;fixture.wait_document=wait_document
                with patch('task_cases.threading.Event',side_effect=[entered,release]):
                    with self.assertRaises(PrefixObserved):
                        fixture.test_ha_task_split_across_log_objects_is_not_published_from_a_prefix()
                self.assertTrue(release.released)

    def test_failed_capture_preserves_original_prefix_assertion_and_releases_put(self):
        import contextlib, io
        from types import SimpleNamespace
        from task_cases import TaskCases
        class Fixture(TaskCases, unittest.TestCase):
            def runTest(self):
                pass
        class ReadyEvent:
            def __init__(self):
                self.released = False
            def wait(self, timeout):
                return True
            def set(self):
                self.released = True
        fixture=Fixture()
        fixture.proxy=Mock()
        writer,follower=Mock(),Mock()
        fixture.engine=Mock(side_effect=[writer,follower])
        fixture.store=SimpleNamespace(request=Mock(return_value=(200,b'',{})))
        entered,release=ReadyEvent(),ReadyEvent()
        original=AssertionError('original prefix missing at20s')
        fixture.wait_document=Mock(side_effect=original)
        def batch(engine,documents):
            self.assertIs(engine,writer)
            self.assertEqual(len(documents),200)
            fixture.store.request('/log/1','PUT',json.dumps({'record_type':'batch','entries':[
                {'payload':{'objectID':'row-0','body':documents[0],
                            '_flapjack_ha_task':{'ordinal':0,'number':42}}}]}))
            fixture.store.request('/log/2','PUT',json.dumps({'record_type':'batch','entries':[
                {'payload':{'_flapjack_ha_task':{'ordinal':1,'number':42}}}]}))
            return 503,b'not confirmed',{}
        fixture.batch=batch
        with patch('task_cases.threading.Event',side_effect=[entered,release]), \
             patch('task_cases.capture_prefix_follower_stack',side_effect=OSError('diagnostic unavailable')) as capture, \
             contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(AssertionError) as failure:
                fixture.test_ha_task_split_across_log_objects_is_not_published_from_a_prefix()
        self.assertIs(failure.exception,original)
        capture.assert_called_once_with(fixture,follower)
        self.assertTrue(release.released,'the pending PUT must be released even when capture fails')

    def test_vector_writes_wait_for_published_tasks_before_dependent_reads(self):
        from types import SimpleNamespace
        from metadata_cases import MetadataCases
        from replace_vector_cases import ReplaceVectorCases

        class Fixture(ReplaceVectorCases, MetadataCases, unittest.TestCase):
            def runTest(self):
                pass

        case = Fixture()
        engine = SimpleNamespace(base='http://local-vector-engine')
        response = (200, json.dumps({'taskID': 41}).encode(), {})
        for name, arguments, admission in [
            ('vector_batch', ([{'objectID': 'one'}],), 'batch'),
            ('vector_stage', ('stage', 0, [{'objectID': 'one'}]), 'replace_stage_call'),
            ('vector_commit', ('stage', 1), 'replace_commit_call'),
        ]:
            with self.subTest(operation=name):
                reads = []
                def status(url, *args, **kwargs):
                    self.assertEqual(url, engine.base + '/1/indexes/docs/task/41')
                    reads.append(url)
                    return (200, json.dumps({'status': 'published' if len(reads) == 2
                                             else 'notPublished'}).encode(), {})
                with patch.object(case, admission, return_value=response, create=True), \
                     patch('metadata_cases.request', side_effect=status), \
                     patch('metadata_cases.time.sleep'):
                    self.assertIs(getattr(case, name)(engine, *arguments), response)
                self.assertEqual(len(reads), 2, 'HTTP success alone must not end the write wait')
                refused = (503, b'not confirmed', {})
                with patch.object(case, admission, return_value=refused, create=True), \
                     patch('metadata_cases.request') as poll:
                    self.assertIs(getattr(case, name)(engine, *arguments), refused)
                poll.assert_not_called()

    def test_slow_200_does_not_end_search_before_actual_503(self):
        import tempfile
        from types import SimpleNamespace
        import batch_limit

        clock = [0.0]
        engines = []

        def engine(*args, **kwargs):
            value = Mock()
            value.base = 'http://local-engine'
            engines.append(value)
            return value

        def respond(url, method, body, timeout):
            count = len(json.loads(body)['requests'])
            status = 200 if count < 20000 else 503
            clock[0] += 10.005945 if count == 16384 else count / 2048
            return status, b'{}', {}

        with tempfile.TemporaryDirectory() as folder:
            proof = SimpleNamespace(prefix='local/run', identities={}, engine=engine,
                                    output=Path(folder), measurements={})
            with patch.object(batch_limit, 'document', side_effect=lambda i, size: {'objectID': str(i)}), \
                 patch.object(batch_limit, 'request', side_effect=respond), \
                 patch.object(batch_limit.time, 'perf_counter', side_effect=lambda: clock[0]), \
                 patch('builtins.print'):
                result = batch_limit.measure(proof)
        slow = next(row for row in result['trials'] if row['documents'] == 16384)
        self.assertEqual(slow['status'], 200)
        self.assertFalse(slow['confirmed_within_10s'])
        self.assertTrue(any(row['confirmed_within_10s'] for row in result['trials']))
        self.assertTrue(any(row['status'] == 503 for row in result['trials']))
        self.assertEqual(result['search_confirmed_documents'], 19999)
        self.assertEqual(result['search_refused_documents'], 20000)
        for value in engines:
            value.process.kill.assert_called_once()
            value.process.wait.assert_called_once()
            value.close.assert_called_once()


class MultipartProxyTests(unittest.TestCase):
    def test_log_list_frontier_fault_and_phase_hook(self):
        store=Mock();store.request.return_value=(200,b'<response/>',{})
        proxy=Proxy(store);seen=[]
        path='/local-bucket/ha/run?list-type=2&prefix=ha%2Frun%2Flog%2Fdocs%2F'
        proxy.before_log_list=seen.append
        try:
            proxy.read_error=True
            self.assertEqual(request(proxy.base+path)[0],503)
            self.assertEqual(seen,[path]);store.request.assert_not_called()
            proxy.read_error=False
            self.assertEqual(request(proxy.base+path)[0],200)
            self.assertEqual(seen,[path,path]);store.request.assert_called_once()
            proxy.read_error=True
            snapshot=path.replace('log%2Fdocs','snapshots%2Fdocs')
            self.assertEqual(request(proxy.base+snapshot)[0],200)
            self.assertEqual(seen,[path,path])
        finally:proxy.close()

    def store(self):
        store = S3Store.__new__(S3Store)
        store.bucket, store.run_prefix, store.client = 'local-bucket', 'ha/run', Mock()
        return store

    def test_multipart_query_forwarding_preserves_completion_condition_and_abort(self):
        store = self.store()
        store.client.create_multipart_upload.return_value = {'UploadId': 'owned-upload', 'ResponseMetadata': {'HTTPStatusCode': 200}}
        store.client.upload_part.return_value = {'ETag': '"part"', 'ResponseMetadata': {'HTTPStatusCode': 200}}
        store.client.complete_multipart_upload.return_value = {'ETag': '"complete"', 'Key': 'ha/run/archive.tar.gz', 'ResponseMetadata': {'HTTPStatusCode': 200}}
        store.client.abort_multipart_upload.return_value = {'ResponseMetadata': {'HTTPStatusCode': 204}}
        path = '/local-bucket/ha/run/archive.tar.gz'
        status, body, _ = store.request(path+'?uploads', 'POST', b'', {'Content-Type': 'application/gzip'})
        self.assertEqual(status, 200)
        self.assertEqual(ET.fromstring(body).findtext('.//{*}UploadId'), 'owned-upload')
        status, _, headers = store.request(path+'?partNumber=1&uploadId=owned-upload', 'PUT', b'part bytes')
        self.assertEqual(status, 200)
        self.assertEqual(headers['ETag'], '"part"')
        xml=b'<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>"part"</ETag></Part></CompleteMultipartUpload>'
        status, body, _ = store.request(path+'?uploadId=owned-upload', 'POST', xml, {'If-None-Match': '*'})
        self.assertEqual(status, 200)
        self.assertIn(b'CompleteMultipartUploadResult', body)
        store.client.complete_multipart_upload.assert_called_once_with(Bucket='local-bucket',Key='ha/run/archive.tar.gz',UploadId='owned-upload',MultipartUpload={'Parts':[{'PartNumber':1,'ETag':'"part"'}]},IfNoneMatch='*')
        self.assertEqual(store.request(path+'?uploadId=owned-upload', 'DELETE')[0], 204)
        store.client.abort_multipart_upload.assert_called_once_with(Bucket='local-bucket',Key='ha/run/archive.tar.gz',UploadId='owned-upload')
        with self.assertRaises(ValueError):
            store.request('/local-bucket/other/archive.tar.gz?uploadId=owned-upload','DELETE')

    def test_proxy_forwards_multipart_post_and_delete(self):
        store=Mock()
        store.request.return_value=(200,b'<response/>',{'Content-Type':'application/xml'})
        proxy=Proxy(store)
        try:
            for method in ['POST','DELETE']:
                status,body,_=request(proxy.base+'/local-bucket/ha/run/archive.tar.gz?uploadId=owned-upload',method,b'body')
                self.assertEqual(status,200)
                self.assertEqual(body,b'<response/>')
            self.assertEqual([c.args[1] for c in store.request.call_args_list],['POST','DELETE'])
        finally:proxy.close()


    def test_presigned_auth_is_forwarded_but_never_captured_in_diagnostics(self):
        store=Mock();store.request.return_value=(200,b'',{})
        proxy=Proxy(store)
        path='/bucket/run/snapshots/id/file.tar.gz?X-Amz-Credential=example-private-access&X-Amz-Security-Token=example-private-token&X-Amz-Signature=example-private-signature'
        try:
            self.assertEqual(request(proxy.base+path,'PUT',b'snapshot',{'If-None-Match':'*'})[0],200)
            self.assertEqual(store.request.call_args.args[0],path)
            self.assertNotIn('example-private',json.dumps(proxy.snapshot_requests))
            self.assertEqual(proxy.snapshot_requests[0]['if_none_match'],'*')
        finally:proxy.close()


class LargeIngestTests(unittest.TestCase):
    def test_backpressure_retries_identical_input_and_records_only_confirmed_receipt(self):
        import importlib.util
        import tempfile
        spec=importlib.util.spec_from_file_location('slice2_large',Path(__file__).with_name('large.py'))
        large=importlib.util.module_from_spec(spec);spec.loader.exec_module(large)
        engine=Mock();engine.base='http://local-engine'
        responses=[(503,b'Index is temporarily unavailable',{}),(200,b'{"taskID":1}',{})]
        with tempfile.TemporaryDirectory() as folder, patch.object(large._slice1,'request',side_effect=responses) as send, patch.object(large._slice1.time,'sleep'), patch.object(large._slice1,'wait_for_published') as wait:
            large.ingest(engine,1,1024,Path(folder))
            self.assertEqual(send.call_count,2)
            wait.assert_called_once_with(engine.base,1)
            self.assertEqual(send.call_args_list[0].args,send.call_args_list[1].args)
            rows=[json.loads(line) for line in (Path(folder)/'accepted.jsonl').read_text().splitlines()]
            self.assertEqual(rows,[{'status':200,'start':0,'count':1}])
            refused=json.loads((Path(folder)/'ingest-refusals.json').read_text())
            self.assertEqual([row['kind'] for row in refused],['index_paused'])


class OwnedMultipartCleanup(unittest.TestCase):
    def test_every_owned_upload_is_aborted_after_first_cleanup_failure(self):
        import importlib.util
        import threading
        from urllib.parse import parse_qs,urlsplit
        spec=importlib.util.spec_from_file_location('slice2_large',Path(__file__).with_name('large.py'))
        large=importlib.util.module_from_spec(spec);spec.loader.exec_module(large)
        for transport_error in (False,True):
            with self.subTest(transport_error=transport_error):
                self.identities={'docs':'local-id'};self.bucket='local-bucket';self.prefix='ha/run'
                self.measurements={};self.store=Mock();started=[];aborted=[];lock=threading.Lock()
                def respond(path,method,body=None,headers=None):
                    query=parse_qs(urlsplit(path).query,keep_blank_values=True)
                    with lock:
                        if method=='POST' and 'uploads' in query:
                            value='owned-'+str(len(started)+1);started.append(value)
                            return 200,('<InitiateMultipartUploadResult><UploadId>'+value+'</UploadId></InitiateMultipartUploadResult>').encode(),{}
                        if method=='PUT':return 503,b'part refused',{}
                        if method=='DELETE':
                            value=query['uploadId'][0];aborted.append(value)
                            if value=='owned-1':
                                if transport_error:raise OSError('injected abort reply loss')
                                return 503,b'cleanup refused',{}
                            return 204,b'',{}
                    raise AssertionError((path,method))
                self.store.request.side_effect=respond
                failure=None
                try:large.completion_race(self)
                except Exception as error:failure=error
                self.assertIsNotNone(failure)
                self.assertEqual(aborted,['owned-1','owned-2'])
                self.assertIsInstance(failure.__cause__,AssertionError,'original part failure must remain visible')


class RegistrationInventoryTests(unittest.TestCase):
    def test_registration_inventory_uses_scoped_sdk_listing_on_every_page(self):
        from types import SimpleNamespace
        from registration_cases import RegistrationCases
        store = S3Store.__new__(S3Store)
        store.bucket, store.run_prefix, store.client = 'local-bucket', 'ha/run', Mock()
        store.client.list_objects_v2.side_effect = [
            {'IsTruncated': True, 'NextContinuationToken': 'page-two',
             'Contents': [{'Key': 'ha/run/case/one'}]},
            {'IsTruncated': False, 'Contents': [{'Key': 'ha/run/case/two'}]},
        ]
        proof = SimpleNamespace(bucket=store.bucket, prefix='ha/run/case', store=store,
            assertEqual=self.assertEqual, assertTrue=self.assertTrue)
        with patch('socket.socket.connect', side_effect=AssertionError('network forbidden')):
            keys = RegistrationCases.registration_object_keys(proof)
        self.assertEqual(keys, ['ha/run/case/one', 'ha/run/case/two'])
        self.assertEqual([call.kwargs for call in store.client.list_objects_v2.call_args_list], [
            {'Bucket': 'local-bucket', 'Prefix': 'ha/run/case/'},
            {'Bucket': 'local-bucket', 'Prefix': 'ha/run/case/', 'ContinuationToken': 'page-two'},
        ])


class RouteCensusTests(unittest.TestCase):
    def test_unknown_batch_pattern_cannot_silently_disappear(self):
        import tempfile
        from route_inventory import batch_action_inventory
        with tempfile.TemporaryDirectory(prefix='ha-census-') as folder:
            engine=Path(folder)
            source=engine/'flapjack-http/src/handlers/objects/batch.rs'
            source.parent.mkdir(parents=True)
            source.write_text('async fn apply() {\n    match action.as_str() {\n        "known" => (),\n        FUTURE_ACTION => (),\n        _ => (),\n    }\n}\nasync fn flush_pending() {}\n')
            with self.assertRaisesRegex(ValueError,'unrecognized batch action pattern'):
                batch_action_inventory(engine)

    def test_multiline_batch_patterns_cannot_silently_disappear(self):
        import tempfile
        from route_inventory import batch_action_inventory
        patterns = [
            ('"futureA"\n            | "futureB"', ['futureA', 'futureB', 'known']),
            ('FUTURE_ACTION\n            | OTHER_ACTION', None),
        ]
        for pattern, expected in patterns:
            with self.subTest(pattern=pattern), tempfile.TemporaryDirectory(prefix='ha-census-') as folder:
                engine = Path(folder)
                source = engine/'flapjack-http/src/handlers/objects/batch.rs'
                source.parent.mkdir(parents=True)
                source.write_text('async fn apply() {\n    match action.as_str() {\n        "known" => (),\n        '+pattern+' => (),\n        _ => (),\n    }\n}\nasync fn flush_pending() {}\n')
                if expected is None:
                    with self.assertRaisesRegex(ValueError, 'unrecognized batch action pattern'):
                        batch_action_inventory(engine)
                else:
                    self.assertEqual(batch_action_inventory(engine), expected)


class RouterMountCensusTests(unittest.TestCase):
    def test_unrecognized_router_mounts_cannot_silently_disappear(self):
        import tempfile
        from route_inventory import router_inventory
        engine = Path(__file__).resolve().parents[2]
        source = (engine/'flapjack-http/src/router.rs').read_text()
        migration = (engine/'flapjack-http/src/handlers/migration/mod.rs').read_text()
        mounts = [
            '.route_service("/new", service)',
            '.nest_service("/new", service)',
            '.nest("/new", Router::new().route("/child", put(handler)))',
        ]
        for mount in mounts:
            with self.subTest(mount=mount), tempfile.TemporaryDirectory(prefix='ha-route-census-') as folder:
                root = Path(folder)
                router = root/'flapjack-http/src/router.rs'
                router.parent.mkdir(parents=True)
                router.write_text(source+'\nfn new_routes() -> Router { Router::new()'+mount+' }\n')
                path = root/'flapjack-http/src/handlers/migration/mod.rs'
                path.parent.mkdir(parents=True)
                path.write_text(migration)
                with self.assertRaisesRegex(ValueError, 'unrecognized router mount'):
                    router_inventory(root)


class RequestScopeCensusTests(unittest.TestCase):
    """Classifications force route review; HTTP tests prove actual enforcement."""
    def test_current_router_has_no_unclassified_scope(self):
        from route_inventory import router_inventory, scope_inventory
        engine = Path(__file__).resolve().parents[2]
        classified = scope_inventory(engine)
        self.assertEqual({(row['method'], row['path']) for row in classified},
                         set(router_inventory(engine)))
        for row in classified:
            self.assertTrue(row['names'], row)
            self.assertTrue(row['check'], row)

    def test_internal_deletion_entry_does_not_classify_unlisted_or_similar_routes(self):
        import re
        import tempfile
        from route_inventory import scope_inventory
        engine = Path(__file__).resolve().parents[2]
        scope_inventory(engine)
        source = (engine/'flapjack-http/src/router.rs').read_text()
        migration = (engine/'flapjack-http/src/handlers/migration/mod.rs').read_text()
        for method, path in [('POST', '/internal/unlisted-token-operation'),
                             ('POST', '/internal/user-token-deletion/second-pass'),
                             ('PUT', '/internal/user-token-deletion')]:
            with self.subTest(method=method, path=path), tempfile.TemporaryDirectory(prefix='token-scope-census-') as folder:
                root = Path(folder)
                router = root/'flapjack-http/src/router.rs'
                router.parent.mkdir(parents=True)
                router.write_text(source+f'\nfn new_routes() -> Router {{ Router::new().route("{path}", {method.lower()}(new_write)) }}\n')
                providers = root/'flapjack-http/src/handlers/migration/mod.rs'
                providers.parent.mkdir(parents=True)
                providers.write_text(migration)
                expected = 'unclassified request scope: '+repr([(method, path)])
                with self.assertRaisesRegex(ValueError, re.escape(expected)):
                    scope_inventory(root)

    def test_runtime_exemptions_are_explicit_and_new_ones_need_review(self):
        from route_inventory import scope_inventory
        engine = Path(__file__).resolve().parents[2]
        rows = scope_inventory(engine)
        self.assertEqual({value for row in rows for value in row['exemptions']}, {
            'POST /1/indexes/*/batch', 'POST /1/indexes/*/queries',
            'POST /1/indexes/*/objects', 'POST /1/indexes/*/recommendations'})
        for entry in [('POST', '/1/indexes/*/clear'), ('PUT', '/1/indexes/*/batch')]:
            with self.subTest(entry=entry), patch('route_inventory._multi_index_scope_exemptions', return_value=[entry]):
                with self.assertRaisesRegex(ValueError, 'unclassified multi-index scope exemption'):
                    scope_inventory(engine)


    def test_new_route_or_method_needs_explicit_scope_classification(self):
        import tempfile
        from route_inventory import scope_inventory
        engine = Path(__file__).resolve().parents[2]
        source = (engine/'flapjack-http/src/router.rs').read_text()
        migration = (engine/'flapjack-http/src/handlers/migration/mod.rs').read_text()
        additions = [
            '.route("/1/indexes/:indexName/new-body-target", post(new_write))',
            '.route("/1/configs/:indexName/status", put(new_write))',
        ]
        for addition in additions:
            with self.subTest(addition=addition), tempfile.TemporaryDirectory(prefix='scope-census-') as folder:
                root = Path(folder)
                router = root/'flapjack-http/src/router.rs'
                router.parent.mkdir(parents=True)
                router.write_text(source+'\nfn new_routes() -> Router { Router::new()'+addition+' }\n')
                providers = root/'flapjack-http/src/handlers/migration/mod.rs'
                providers.parent.mkdir(parents=True)
                providers.write_text(migration)
                with self.assertRaisesRegex(ValueError, 'unclassified request scope'):
                    scope_inventory(root)


if __name__ == '__main__':
    unittest.main()
