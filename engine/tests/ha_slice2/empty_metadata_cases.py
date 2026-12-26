"""Metadata publication must not require a preceding document write or read."""
import json
import time
from step1_probe import api, request


class EmptyMetadataCases:
    def wait_empty_metadata_task(self, engine, tenant, task):
        # A follower may spend its 100ms freshness budget before replay finishes.
        # Retry only that refusal, honoring its hint inside the existing 15s bound.
        deadline = time.monotonic() + 15
        while True:
            remaining = deadline - time.monotonic()
            self.assertGreater(remaining, 0, 'metadata task did not publish within 15s')
            code, raw, headers = request(
                engine.base + f'/1/indexes/{tenant}/task/{task}', timeout=remaining)
            self.assertLess(time.monotonic(), deadline, raw)
            if code == 503:
                self.assertEqual(json.loads(raw), {
                    'message': 'Index is temporarily unavailable', 'status': 503})
                self.assertEqual({k.lower(): v for k, v in headers.items()}.get('retry-after'), '1')
            else:
                self.assertIn(code, (200, 404), raw)
                if code == 200 and json.loads(raw)['status'] == 'published':
                    return
            time.sleep(min(1 if code == 503 else .02, max(0, deadline - time.monotonic())))

    def empty_metadata_first(self, promoted):
        env = {'FLAPJACK_HA_INDEX_IDENTITIES': None}
        original = self.engine('empty-original', promote=False, extra_env=env)
        follower = self.engine('empty-follower', promote=False, extra_env=env)
        observer = self.engine('empty-observer', promote=False, extra_env=env) if promoted else follower
        cases = [
            ('settings', 'PUT', 'settings', {'searchableAttributes': ['title'], 'attributesForFaceting': ['marker'], 'hitsPerPage': 7}, 'settings'),
            ('rule', 'PUT', 'rules/r', {'objectID': 'r', 'consequence': {'userData': {'marker': 'first'}}}, 'save_rule'),
            ('rules', 'POST', 'rules/batch', [{'objectID': 'r', 'consequence': {}}], 'save_rules'),
            ('clear-rules', 'POST', 'rules/clear', {}, 'clear_rules'),
            ('delete-missing-rule', 'DELETE', 'rules/missing', None, 'delete_rule'),
            ('synonym', 'PUT', 'synonyms/s', {'objectID': 's', 'type': 'synonym', 'synonyms': ['oak', 'tree']}, 'save_synonym'),
            ('synonyms', 'POST', 'synonyms/batch', [{'objectID': 's', 'type': 'synonym', 'synonyms': ['oak', 'tree']}], 'save_synonyms'),
            ('clear-synonyms', 'POST', 'synonyms/clear', {}, 'clear_synonyms'),
            ('delete-missing-synonym', 'DELETE', 'synonyms/missing', None, 'delete_synonym'),
            ('clear', 'POST', 'clear', {}, 'clear_index'),
        ]
        for name, method, suffix, body, operation in cases:
            with self.subTest(first_write=name, promoted=promoted):
                tenant = 'empty-' + name
                self.identities[tenant] = self.identities['docs'] + '-' + tenant
                for engine in dict.fromkeys([original, follower, observer]):
                    code, raw, _ = self.register(engine, self.registration_body(tenant))
                    self.assertEqual(code, 202, raw)
                    self.wait_registered(engine, tenant)
                def promote(engine, number):
                    code, raw, _ = request(engine.base + '/internal/ha/promote', 'POST',
                                          {'tenant_id': tenant, 'promotion_number': number}, timeout=180)
                    self.assertEqual(code, 200, raw)
                promote(original, 1)
                if promoted:
                    promote(follower, 2)
                # Complete the promotion fixture before testing metadata-first
                # publication. Otherwise the observer's 100ms task-read budget
                # also has to replay the setup's takeover records. Cold follower
                # frontier/refusal behavior is covered by the read-frontier suite.
                promotion = 2 if promoted else 1
                ready_by = time.monotonic() + 15
                while True:
                    state = self.registered_status(observer, tenant)
                    self.assertEqual(state['source_seq'], 0, state)
                    self.assertNotEqual(state['state'], 'needs_rebuild', state)
                    if (state['promotion_number'] == promotion
                            and state['last_applied_slot'] == promotion
                            and state['end_confirmed_at_ms'] is not None):
                        break
                    self.assertLess(time.monotonic(), ready_by, 'observer did not apply the setup promotion')
                    time.sleep(.02)
                writer = follower if promoted else original
                # No public reads or document writes before this first metadata call.
                code, raw, _ = request(writer.base + f'/1/indexes/{tenant}/' + suffix, method, body)
                self.assertEqual(code, 200, raw)
                reply = json.loads(raw)
                task = reply['taskID']
                if name == 'delete-missing-rule':
                    self.assertIsInstance(reply['updatedAt'], str)
                elif name == 'delete-missing-synonym':
                    self.assertIsInstance(reply['deletedAt'], str)
                for engine in [writer, observer]:
                    self.wait_empty_metadata_task(engine, tenant, task)
                    if name == 'settings':
                        settings = api(engine.base, f'/1/indexes/{tenant}/settings')
                        for field, value in body.items():
                            self.assertEqual(settings[field], value)
                    elif name in ('rule', 'rules'):
                        self.assertEqual(api(engine.base, f'/1/indexes/{tenant}/rules/r')['objectID'], 'r')
                    elif name in ('synonym', 'synonyms'):
                        self.assertEqual(api(engine.base, f'/1/indexes/{tenant}/synonyms/s')['synonyms'], ['oak', 'tree'])
                    elif name in ('clear-rules', 'delete-missing-rule'):
                        self.assertEqual(api(engine.base, f'/1/indexes/{tenant}/rules/search', 'POST', {})['hits'], [])
                    elif name in ('clear-synonyms', 'delete-missing-synonym'):
                        self.assertEqual(api(engine.base, f'/1/indexes/{tenant}/synonyms/search', 'POST', {})['hits'], [])
                    self.assertEqual(api(engine.base, f'/1/indexes/{tenant}/query', 'POST', {'query': ''})['nbHits'], 0)
                rows = [row for log in self.logs(tenant) for row in log['entries']]
                self.assertEqual([row['op_type'] for row in rows], [operation])
        self.measurements['empty_metadata_promoted' if promoted else 'empty_metadata_registered'] = {
            'independent_first_write_routes': len(cases), 'documents': 0, 'task_published_on_writer_and_follower': True}

    def test_ha_empty_registered_index_metadata_first_publishes_without_documents(self):
        self.empty_metadata_first(False)

    def test_ha_empty_promoted_index_metadata_first_publishes_without_documents(self):
        self.empty_metadata_first(True)
