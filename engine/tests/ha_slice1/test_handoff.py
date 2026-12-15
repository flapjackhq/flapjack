"""Offline checks of handoff verdicts; no engine or object store is started."""
import unittest
from unittest.mock import patch
from handoff import assert_states, assert_records, run_directions, configure_vectors, replace_all_objects, vector_hit

class HandoffStateTests(unittest.TestCase):
    def test_restore_mode_tests_forward_without_starting_or_claiming_reverse(self):
        from unittest.mock import Mock
        for succeeds in (True, False):
            forward = Mock(return_value=['old', 'candidate'])
            if not succeeds:
                forward.side_effect = AssertionError('forward failed')
            reverse = Mock(side_effect=AssertionError('must never restart old binary'))
            result = run_directions(['old'], forward, reverse,
                                    rollback_mode='restore_pre_upgrade_backup')
            forward.assert_called_once_with(['old'])
            reverse.assert_not_called()
            self.assertEqual(result['forward']['passed'], succeeds)
            self.assertTrue(result['forward']['measured'])
            self.assertFalse(result['reverse']['measured'])
            self.assertTrue(result['reverse']['skipped'])
            self.assertNotIn('passed', result['reverse'])

    def test_unknown_rollback_contract_refuses_before_any_leg(self):
        from unittest.mock import Mock
        forward, reverse = Mock(), Mock()
        with self.assertRaises(ValueError):
            run_directions([], forward, reverse, rollback_mode='best_effort')
        forward.assert_not_called()
        reverse.assert_not_called()

    def test_production_ha_replacement_waits_for_stage_before_commit(self):
        from types import SimpleNamespace
        pending, operations, identities = [], [], []
        records = [{'objectID':'vector', '_vectors':{'default':[1.,0.,0.]}}]
        def public_api(base, path, method='GET', body=None):
            if method == 'GET':
                self.assertEqual(path, pending.pop())
                return {'status':'published'}
            self.assertFalse(pending, 'used a destination before its task published')
            self.assertEqual(path, '/internal/ha/replace')
            self.assertEqual(body['tenant_id'], 'docs')
            action = 'stage' if 'part' in body else 'commit'
            operations.append(action)
            if action == 'stage':
                import uuid
                self.assertEqual(str(uuid.UUID(body['id'])), body['id'])
                identities.append(body['id'])
                self.assertEqual(set(body), {'tenant_id','id','part','records'})
                self.assertEqual(body['records'], records)
                self.assertEqual(body['part'], 0)
            else:
                self.assertEqual(body['id'], identities[0])
                self.assertEqual(set(body), {'tenant_id','id','parts'})
                self.assertEqual(body['parts'], 1)
            task = len(operations)
            pending.append(f'/1/indexes/docs/task/{task}')
            return {'taskID':task}
        with patch('handoff.api', side_effect=public_api):
            replace_all_objects(SimpleNamespace(base='http://127.0.0.1'), records)
        self.assertEqual(operations, ['stage','commit'])
        self.assertFalse(pending)

    def test_supplied_vector_readback_refuses_missing_or_text_fallback_hits(self):
        from types import SimpleNamespace
        engine = SimpleNamespace(base='http://127.0.0.1')
        for hits in ([], [{'objectID':'vector','_score':0}], [{'objectID':'other','_score':100}]):
            with self.subTest(hits=hits), patch('handoff.api',return_value={'results':[{'hits':hits}]}):
                with self.assertRaises(AssertionError):vector_hit(engine)
        with patch('handoff.api',return_value={'results':[{'hits':[{'objectID':'vector','_score':100}]}]}):
            self.assertEqual(vector_hit(engine)['objectID'], 'vector')

    def test_vector_configuration_uses_public_settings_and_waits_for_publication(self):
        from types import SimpleNamespace
        calls = []
        def public_request(url, method='GET', body=None):
            self.assertTrue(url.endswith('/1/indexes/docs/settings'))
            self.assertEqual(method, 'PUT')
            self.assertEqual(body['embedders']['default'], {'source':'userProvided','dimensions':3})
            return 200, b'{"taskID":7}', {}
        def public_api(base, path, method='GET', body=None):
            calls.append((path, method, body))
            self.assertEqual((path, method), ('/1/indexes/docs/task/7', 'GET'))
            return {'status':'published'}
        with patch('handoff.request', side_effect=public_request), patch('handoff.api', side_effect=public_api):
            self.assertTrue(configure_vectors(SimpleNamespace(base='http://127.0.0.1')))
        self.assertEqual(len(calls), 1)

    def test_only_the_exact_predecessor_capability_refusal_disables_vectors(self):
        import json
        from types import SimpleNamespace
        body = {'message':'This operation is not available on a high-availability index','status':409}
        for status,message,reachable in [(409,body['message'],False),(400,body['message'],None),
                                         (409,'different refusal',None),(503,'unavailable',None)]:
            with self.subTest(status=status,message=message), patch('handoff.request',
                    return_value=(status,json.dumps({**body,'message':message}).encode(),{})):
                if reachable is False:
                    self.assertFalse(configure_vectors(SimpleNamespace(base='http://127.0.0.1')))
                else:
                    with self.assertRaises(AssertionError):configure_vectors(SimpleNamespace(base='http://127.0.0.1'))

    def test_each_handoff_leg_records_its_elapsed_time_and_chains_state(self):
        observed = []
        def forward(state):
            observed.append(('forward', state))
            return state + ['candidate-accepted']
        def reverse(state):
            observed.append(('reverse', state))
            return state
        with patch('handoff.time.monotonic', side_effect=[10., 12.5, 20., 24.]):
            results = run_directions(['predecessor-accepted'], forward, reverse)
        self.assertEqual(observed, [('forward', ['predecessor-accepted']),
                                    ('reverse', ['predecessor-accepted', 'candidate-accepted'])])
        self.assertEqual(results['forward'], {'passed':True, 'measured':True, 'seconds':2.5})
        self.assertEqual(results['reverse'], {'passed':True, 'measured':True, 'seconds':4.})

    def test_reverse_still_runs_on_the_original_content_after_a_forward_refusal(self):
        observed = []
        def forward(state):
            raise AssertionError('candidate held')
        def reverse(state):
            observed.append(state)
            return state
        with patch('handoff.time.monotonic', side_effect=[1., 4., 7., 11.]):
            results = run_directions({'acknowledged': 'old'}, forward, reverse)
        self.assertEqual(observed, [{'acknowledged': 'old'}])
        self.assertEqual(results['forward'], {'passed':False, 'error':'candidate held', 'measured':True, 'seconds':3.})
        self.assertEqual(results['reverse'], {'passed':True, 'measured':True, 'seconds':4.})

    def test_reverse_checks_the_candidate_acknowledgements_and_reports_its_own_refusal(self):
        def forward(state):
            return {**state, 'candidate-acknowledged': 'new'}
        def reverse(state):
            self.assertEqual(state, {'acknowledged':'old', 'candidate-acknowledged':'new'})
            raise AssertionError('predecessor held')
        with patch('handoff.time.monotonic', side_effect=[5., 7., 9., 12.]):
            results = run_directions({'acknowledged':'old'}, forward, reverse)
        self.assertEqual(results['forward'], {'passed':True, 'measured':True, 'seconds':2.})
        self.assertEqual(results['reverse'], {'passed':False, 'error':'predecessor held', 'measured':True, 'seconds':3.})

    def states(self):
        common = {'held':None,'promotion_number':1,'writer_id':'writer','last_applied_slot':9,'source_seq':14,'end_confirmed_at_ms':100}
        return (dict(common,role='writer',writable=True,state='writer'),
                dict(common,role='follower',writable=False,state='following'))

    def test_ready_writer_and_follower_at_the_exact_log_end(self):
        writer,follower=self.states()
        assert_states(writer,follower)

    def test_refuses_held_unwritable_lagging_or_wrong_leader(self):
        for side,field,value in [(0,'held','settings invalid'),(0,'writable',False),(0,'role','follower'),
                                 (1,'held','restore failed'),(1,'writable',True),(1,'role','writer'),
                                 (1,'last_applied_slot',8),(1,'source_seq',13),(1,'promotion_number',0),
                                 (1,'writer_id','another-writer'),(1,'end_confirmed_at_ms',None)]:
            with self.subTest(side=side,field=field):
                states=list(self.states());states[side][field]=value
                with self.assertRaises(AssertionError):assert_states(*states)

    def test_content_check_refuses_a_lost_changed_or_extra_record(self):
        expected = {'acknowledged': {'value': 7}}
        for documents in ({}, {'acknowledged': {'value': 6}},
                          {'acknowledged': {'value': 7}, 'unexpected': {}}):
            with self.subTest(documents=documents), patch('handoff.view', return_value={'documents':documents}):
                with self.assertRaises(AssertionError):assert_records(None, expected)
        with patch('handoff.view', return_value={'documents':{'acknowledged':{'value':7}}}):
            assert_records(None, expected)

if __name__=='__main__':unittest.main()
