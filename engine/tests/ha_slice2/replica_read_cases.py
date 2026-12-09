"""Replica settings and tasks use the primary's single durable HA log."""
import json
import time
from step1_probe import api, request, ensure_writer


class ReplicaReadCases:
    def replica_settings_rows(self):
        return [row for row in self.committed_rows() if row['op_type'] == 'settings']

    def wait_replica_ranking(self, engine, name, ranking, ids):
        deadline = time.monotonic() + 20
        while True:
            settings = api(engine.base, f'/1/indexes/{name}/settings')
            result = api(engine.base, f'/1/indexes/{name}/query', 'POST', {'query': ''})
            if settings.get('customRanking') == ranking and result['nbHits'] == len(ids) and [r['objectID'] for r in result['hits']] == ids:
                break
            self.assertLess(time.monotonic(), deadline, (name, settings, result))
            time.sleep(.03)
        self.assertEqual(settings['primary'], 'docs')
        self.assertNotIn('_flapjack_ha_replicas', settings)

    def wait_replica_task_published(self, engine, number):
        deadline = time.monotonic() + 15
        while True:
            code, raw, _ = request(engine.base + f'/1/indexes/price-a/task/{number}')
            self.assertIn(code, (200, 404), raw)
            if code == 200 and json.loads(raw)['status'] == 'published':
                return
            self.assertLess(time.monotonic(), deadline, (engine.base, code, raw))
            time.sleep(.02)

    def assert_restored_replica_task_matches_primary(self, engine, number, expected_status):
        primary = request(engine.base + f'/1/indexes/docs/task/{number}')
        alias = request(engine.base + f'/1/indexes/price-a/task/{number}')
        self.assertEqual(alias[:2], primary[:2])
        self.assertEqual(primary[0], 200, primary[1])
        response = json.loads(primary[1])
        self.assertEqual(response['status'], expected_status)
        self.assertEqual(response['pendingTask'], expected_status != 'published')
        if expected_status == 'published':
            self.assertGreater(response['sourceSeq'], 0)
        else:
            self.assertNotIn('sourceSeq', response)

    def test_ha_replica_settings_one_primary_row_task_alias_and_promotion(self):
        writer = self.engine()
        follower = self.engine('replica-task-follower', promote=False)
        self.configure_ha_views(writer)
        self.wait_ha_view_family(follower, ['docs', 'price-a', 'price-b'], 3)
        before = len(self.replica_settings_rows())
        code, raw, _ = request(writer.base + '/1/indexes/price-a/settings', 'PUT',
                               {'customRanking': ['asc(price)']})
        self.assertEqual(code, 200, raw)
        task = json.loads(raw)['taskID']
        self.wait_replica_task_published(writer, task)
        rows = self.replica_settings_rows()
        self.assertEqual(len(rows), before + 1)
        self.assertEqual(rows[-1]['payload']['_flapjack_ha_replicas']['price-a']['customRanking'], ['asc(price)'])
        self.assertEqual(rows[-1]['payload']['customRanking'], ['desc(price)'])
        self.assertEqual(rows[-1]['payload']['_flapjack_ha_task']['number'], task)
        self.assertTrue(rows[-1]['payload']['_flapjack_ha_task']['eligible'])
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        restored = self.engine('replica-task-restored', promote=False)
        for engine in [writer, follower, restored]:
            self.wait_replica_ranking(engine, 'price-a', ['asc(price)'], ['low', 'mid', 'high'])
            self.wait_replica_ranking(engine, 'price-b', ['desc(price)'], ['high', 'mid', 'low'])
            if engine is restored:
                self.assert_restored_replica_task_matches_primary(engine, task, 'published')
            else:
                self.wait_replica_task_published(engine, task)
        self.assertEqual(self.promote(follower, 2)[0], 200)
        self.wait_replica_task_published(follower, task)
        code, raw, _ = request(follower.base + '/1/indexes/price-a/settings', 'PUT',
                               {'customRanking': ['desc(price)']})
        self.assertEqual(code, 200, raw)
        latest = json.loads(raw)['taskID']
        self.wait_replica_task_published(follower, latest)
        after = self.engine('replica-task-after-promotion', promote=False)
        for engine in [follower, restored, after]:
            self.wait_replica_ranking(engine, 'price-a', ['desc(price)'], ['high', 'mid', 'low'])
            if engine is after:
                self.assert_restored_replica_task_matches_primary(engine, latest, 'published')
            else:
                self.wait_replica_task_published(engine, latest)
        code, raw, _ = request(after.base + f'/1/indexes/second/task/{latest}')
        self.assertEqual(code, 200, raw)
        self.assertEqual(json.loads(raw), {'status': 'notPublished', 'pendingTask': True})
        # The actual second-index writer can prove this other index's number
        # was never issued there; the restored follower cannot.
        self.assertEqual(request(writer.base + f'/1/indexes/second/task/{latest}')[0], 404)

    def test_ha_replica_forward_changes_all_views_in_one_primary_settings_row(self):
        writer = self.engine()
        self.configure_ha_views(writer)
        before = len(self.replica_settings_rows())
        code, raw, _ = request(writer.base + '/1/indexes/docs/settings?forwardToReplicas=true',
                               'PUT', {'customRanking': ['asc(price)']})
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        self.assertEqual(len(self.replica_settings_rows()), before + 1)
        follower = self.engine('replica-forward-follower', promote=False)
        for engine in [writer, follower]:
            for name in ['price-a', 'price-b']:
                self.wait_replica_ranking(engine, name, ['asc(price)'], ['low', 'mid', 'high'])
        row = self.replica_settings_rows()[-1]
        self.assertEqual(set(row['payload']['_flapjack_ha_replicas']), {'price-a', 'price-b'})
        self.assertEqual({p.name for p in (self.root / 'data/price-a').iterdir()}, {'settings.json'})
        self.assertEqual({p.name for p in (self.root / 'data/price-b').iterdir()}, {'settings.json'})

    def test_ha_replica_reads_are_primary_bound_and_resource_writes_are_400(self):
        writer = self.engine()
        self.configure_ha_views(writer)
        code, raw, _ = self.register(writer, self.registration_body(tenant='other', identity='isolated-other'))
        self.assertEqual(code, 202, raw)
        self.wait_registered(writer, 'other')
        ensure_writer(writer, 'other')
        self.assertEqual(self.batch(writer, [{'objectID': 'b-only', 'marker': 'B'}], 'other')[0], 200)
        self.metadata_call(writer, 'PUT', 'rules/r', {'objectID': 'r', 'consequence': {'userData': {'owner': 'A'}}})
        self.metadata_call(writer, 'PUT', 'synonyms/s', {'objectID': 's', 'type': 'synonym', 'synonyms': ['oak', 'tree']})
        before = self.logs(include_takeovers=True)
        mutations = [
            ('PUT', 'one', {'marker': 'refused'}), ('DELETE', 'low', None),
            ('POST', '', {'objectID': 'one'}),
            ('POST', 'batch', {'requests': [{'action': 'addObject', 'body': {'objectID': 'one'}}]}),
            ('POST', 'low/partial', {'marker': 'refused'}), ('POST', 'clear', {}),
            ('POST', 'deleteByQuery', {'query': ''}),
            ('PUT', 'rules/x', {'objectID': 'x', 'consequence': {}}), ('DELETE', 'rules/r', None),
            ('POST', 'rules/batch', [{'objectID': 'x', 'consequence': {}}]), ('POST', 'rules/clear', {}),
            ('PUT', 'synonyms/x', {'objectID': 'x', 'type': 'synonym', 'synonyms': ['x', 'y']}),
            ('DELETE', 'synonyms/s', None),
            ('POST', 'synonyms/batch', [{'objectID': 'x', 'type': 'synonym', 'synonyms': ['x', 'y']}]),
            ('POST', 'synonyms/clear', {}),
        ]
        for method, suffix, body in mutations:
            path = '/1/indexes/price-a' + ('/' + suffix if suffix else '')
            code, raw, _ = request(writer.base + path, method, body)
            self.assertEqual(code, 400, (method, suffix, raw))
        self.assertEqual(self.logs(include_takeovers=True), before)
        follower = self.engine('replica-read-follower', promote=False)
        self.assertEqual(self.register(follower, self.registration_body(tenant='other', identity='isolated-other'))[0], 202)
        self.wait_registered(follower, 'other')
        for engine in [writer, follower]:
            self.wait_replica_ranking(engine, 'price-a', ['desc(price)'], ['high', 'mid', 'low'])
            self.assertEqual(api(engine.base, '/1/indexes/price-a/low')['price'], 1)
            objects = api(engine.base, '/1/indexes/*/objects', 'POST', {'requests': [
                {'indexName': 'price-a', 'objectID': 'low'},
                {'indexName': 'price-a', 'objectID': 'b-only'},
                {'indexName': 'other', 'objectID': 'b-only'},
            ]})['results']
            self.assertEqual([row['objectID'] if row else None for row in objects], ['low', None, 'b-only'])
            self.assertEqual(request(engine.base + '/1/indexes/price-a/b-only')[0], 404)
            self.assertEqual(api(engine.base, '/1/indexes/price-a/browse', 'POST', {})['nbHits'], 3)
            self.assertEqual(api(engine.base, '/1/indexes/price-a/rules/r')['objectID'], 'r')
            self.assertEqual(api(engine.base, '/1/indexes/price-a/synonyms/s')['objectID'], 's')
            result = api(engine.base, '/1/indexes/*/queries', 'POST', {'requests': [
                {'indexName': 'price-a', 'params': 'query='}, {'indexName': 'other', 'params': 'query='}]})
            self.assertEqual([r['objectID'] for r in result['results'][0]['hits']], ['high', 'mid', 'low'])
            self.assertEqual([r['objectID'] for r in result['results'][1]['hits']], ['b-only'])

    def queued_replica_scope_drift(self, secured):
        import base64, hashlib, hmac
        setup = self.engine(enabled=False, promote=False)
        code, raw, _ = request(setup.base+'/1/keys', 'POST', {
            'acl': ['search', 'editSettings', 'settings'],
            'indexes': ['docs', 'price-a'] if secured else ['docs'],
        })
        self.assertEqual(code, 200)
        key = json.loads(raw)['key']
        if secured:
            params = 'restrictIndices=docs'
            signature = hmac.new(key.encode(), params.encode(), hashlib.sha256).hexdigest()
            key = base64.b64encode((signature+params).encode()).decode()
        setup.close()
        gate = self.root/'scope-drift-handoff'
        gate.with_suffix('.release').write_text('initial setup\n')
        writer = self.engine(extra_env={'FLAPJACK_HA_TEST_SETTINGS_HANDOFF_GATE':str(gate)})
        follower = self.engine('scope-follower', promote=False)
        seed = {'objectID':'kept','marker':'acknowledged'}
        code, raw, _ = self.batch(writer, [seed])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        linked = self.metadata_call(writer, 'PUT', 'settings', {'replicas':['price-a']})
        self.wait_settings_published(writer, linked['taskID'])
        self.wait_document(follower, 'kept', seed)
        self.wait_metadata_matches(follower, self.metadata_view(writer))
        gate.with_suffix('.reached').unlink()
        gate.with_suffix('.release').unlink()
        try:
            blocker = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage':20})
            deadline = time.monotonic()+10
            while not gate.with_suffix('.reached').exists():
                self.assertLess(time.monotonic(), deadline, 'settings barrier not reached')
                time.sleep(.01)
            removed = self.metadata_call(writer, 'PUT', 'settings', {'replicas':[]})
            code, raw, _ = request(writer.base+'/1/indexes/docs/settings', 'PUT',
                {'replicas':['price-a'],'hitsPerPage':7}, {'X-Algolia-API-Key':key})
            self.assertEqual(code, 200, raw)
            task = json.loads(raw)['taskID']
        finally:
            gate.with_suffix('.release').write_text('continue\n')
        self.wait_settings_published(writer, blocker['taskID'])
        self.wait_settings_published(writer, removed['taskID'])
        deadline = time.monotonic()+10
        while True:
            code, raw, _ = request(writer.base+f'/1/indexes/docs/task/{task}')
            if code != 200 or json.loads(raw).get('status') != 'notPublished':
                break
            self.assertLess(time.monotonic(), deadline, 'queued task did not finish')
            time.sleep(.01)
        self.wait_metadata_matches(follower, self.metadata_view(writer))
        for engine in [writer, follower]:
            settings = api(engine.base, '/1/indexes/docs/settings')
            self.assertEqual(settings['hitsPerPage'], 20, 'whole task must apply nothing')
            self.assertFalse(settings.get('replicas'), settings)
            self.assert_acknowledged_documents(engine, {'kept':{'marker':'acknowledged'}})
        self.assertEqual((code, json.loads(raw)),
            (400, {'message':'The task failed.','status':400,'code':'task_failed'}))
        follower_code, follower_raw, _ = request(follower.base+f'/1/indexes/docs/task/{task}')
        answer = json.loads(follower_raw)
        self.assertEqual((follower_code, answer.get('status'), answer.get('pendingTask')),
            (200, 'notPublished', True))
        self.assertFalse(any(row.get('payload',{}).get('_flapjack_ha_task',{}).get('number') == task
                             for row in self.committed_rows()), 'failure must not receive a successful certificate')

    def test_ha_queued_replica_scope_drift_parent(self):
        self.queued_replica_scope_drift(False)

    def test_ha_queued_replica_scope_drift_secured(self):
        self.queued_replica_scope_drift(True)
