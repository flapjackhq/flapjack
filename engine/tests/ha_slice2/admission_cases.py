"""HTTP certainty follows the actual HA task-admission boundary."""
import json
import re
import time
import fcntl
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from step1_probe import api, request


class AdmissionCases:
    def header_superseded_fixture(self):
        writer = self.engine()
        self.assertEqual(self.batch(writer, [{'objectID': 'seed', 'marker': 'accepted'}])[0], 200)
        successor = self.engine('header-successor', promote=False)
        self.wait_document(successor, 'seed', {'marker': 'accepted'})
        self.assertEqual(self.promote(successor, 2)[0], 200)
        self.wait_fenced(writer)
        return writer, successor

    def test_ha_multi_index_refusal_never_claims_non_admission(self):
        self.identities['fenced'] = self.identities['docs'] + '-fenced'
        writer = self.engine()
        self.assertEqual(self.batch(writer, [{'objectID': 'counter', 'count': 0}])[0], 200)
        successor = self.engine('multi-successor', promote=False)
        self.wait_document(successor, 'counter', {'count': 0})
        code, raw, _ = request(successor.base + '/internal/ha/promote', 'POST', {
            'tenant_id': 'fenced', 'promotion_number': 2})
        self.assertEqual(code, 200, raw)
        deadline = time.monotonic() + 8
        while api(writer.base, '/internal/ha/status?tenant_id=fenced')['writable']:
            self.assertLess(time.monotonic(), deadline, 'second index did not fence')
            time.sleep(.02)
        increment = {'indexName': 'docs', 'action': 'partialUpdateObject',
                     'body': {'objectID': 'counter', 'count': {'_operation': 'Increment', 'value': 1}}}
        refused = {'indexName': 'fenced', 'action': 'addObject', 'body': {'objectID': 'refused'}}
        for requests in ([increment, refused], [refused, increment]):
            with self.subTest(first=requests[0]['indexName']):
                code, raw, headers = request(writer.base + '/1/indexes/*/batch', 'POST', {'requests': requests})
                if code == 200:
                    self.stop_for_safety('200 from a stale writer', {'body': raw.decode()})
                self.assertEqual(code, 503, raw)
                # The healthy first group committed once; a refused first group
                # must not execute the later increment. Never re-send this route.
                self.assertEqual(api(writer.base, '/1/indexes/docs/counter')['count'], 1)
                if requests[0]['indexName'] == 'docs':
                    rows = self.committed_rows()
                    self.assertEqual(len(rows), 2)
                    task_id = rows[-1]['payload']['_flapjack_ha_task']['number']
                    self.assertIsInstance(task_id, int)
                    self.assertEqual(json.loads(raw), {
                        'message': 'Earlier index groups committed; later group was refused: Index is temporarily unavailable. Nothing of the refused group was admitted; inspect committedTaskIDs. Do not resend the whole batch.',
                        'status': 503, 'taskID': task_id, 'committedTaskIDs': {'docs': task_id}})
                    # true forbids a whole-batch resend because docs committed;
                    # it does not imply uncertainty about the refused group.
                    lowered = {name.lower(): value for name, value in headers.items()}
                    self.assertEqual(lowered.get('x-flapjack-write-ambiguous'), 'true')
                    self.assertNotIn('retry-after', lowered)
                else:
                    self.assertEqual(json.loads(raw), {'message': 'Index is temporarily unavailable', 'status': 503})
                    self.assertNotIn('x-flapjack-write-ambiguous', {name.lower(): value for name, value in headers.items()})

    def test_ha_multi_index_legacy_body_never_claims_non_admission(self):
        writer = self.engine()
        code, raw, headers = request(writer.base + '/1/indexes/*/batch', 'POST', {'objectID': 'legacy'})
        self.assertEqual(code, 403, raw)
        self.assertEqual(json.loads(raw), {'message': 'HA writes are not configured for this index', 'status': 403})
        self.assertNotIn('x-flapjack-write-ambiguous', {name.lower(): value for name, value in headers.items()})
        self.assertEqual(self.committed_rows(), [])

    def test_ha_metadata_refusals_use_the_same_pre_task_header(self):
        writer, successor = self.header_superseded_fixture()
        before = self.metadata_view(successor)
        local_rows = self.committed_rows()
        for method, path, body in [
            ('PUT', '/1/indexes/docs/settings', {'hitsPerPage': 7}),
            ('PUT', '/1/indexes/docs/rules/refused-rule', {
                'objectID': 'refused-rule', 'condition': {'pattern': 'old', 'anchoring': 'is'},
                'consequence': {'params': {'query': 'new'}}}),
            ('PUT', '/1/indexes/docs/synonyms/refused-synonym', {
                'objectID': 'refused-synonym', 'type': 'synonym', 'synonyms': ['alpha', 'beta']}),
            ('POST', '/1/indexes/docs/clear', {}),
            ('POST', '/1/indexes/docs/deleteByQuery', {'filters': 'objectID:seed'}),
            ('POST', '/internal/ha/replace', {
                'tenant_id': 'docs', 'id': 'refused-stage', 'part': 0,
                'records': [{'objectID': 'replacement'}]}),
        ]:
            with self.subTest(path=path):
                code, raw, headers = request(writer.base + path, method, body)
                if code == 200:
                    self.stop_for_safety('200 from a stale writer', {'path': path, 'body': raw.decode()})
                self.assertEqual(code, 503, raw)
                self.assertEqual(json.loads(raw), {'message': 'Index is temporarily unavailable', 'status': 503})
                headers = {name.lower(): value for name, value in headers.items()}
                self.assertEqual(headers.get('retry-after'), '1')
                self.assertEqual(headers.get('x-flapjack-write-ambiguous'), 'false')
                self.assertEqual(self.committed_rows(), local_rows)
                self.assertEqual(self.metadata_view(successor), before)

    def test_ha_superseded_delete_by_query_refuses_before_any_delete(self):
        gate = self.root / 'delete-by-query-admitted'
        writer = self.engine(extra_env={'FLAPJACK_HA_TEST_DELETE_BY_QUERY_GATE': str(gate)})
        self.configure_ha_views(writer)
        successor = self.engine('delete-by-successor', promote=False)
        names = ['docs', 'price-a', 'price-b']
        self.wait_ha_view_family(successor, names, 3)
        self.assert_view_hits(successor, names, ['high', 'mid', 'low'])
        before = self.committed_rows()
        # The request passes its first admission and collects matching ids while
        # this is still the writer. Fence it before replica sync and admission 2.
        gate.with_suffix('.armed').touch()
        with ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(request, writer.base + '/1/indexes/docs/deleteByQuery',
                                  'POST', {'filters': 'category:keep'})
            try:
                deadline = time.monotonic() + 5
                while not gate.with_suffix('.reached').exists():
                    self.assertFalse(pending.done(), 'request finished before the between-admissions gate')
                    self.assertLess(time.monotonic(), deadline, 'request never reached its second admission')
                    time.sleep(.01)
                self.assertEqual(self.promote(successor, 2)[0], 200)
                self.wait_fenced(writer)
            finally:
                gate.with_suffix('.release').touch()
            code, raw, headers = pending.result(timeout=10)
        self.assertEqual(code, 503, raw)
        self.assertEqual(json.loads(raw), {'message': 'Index is temporarily unavailable', 'status': 503})
        headers = {name.lower(): value for name, value in headers.items()}
        self.assertEqual(headers.get('retry-after'), '1')
        self.assertEqual(headers.get('x-flapjack-write-ambiguous'), 'false')
        self.assertNotIn('taskID', json.loads(raw))
        self.assertEqual(self.committed_rows(), before)
        self.assert_view_hits(successor, names, ['high', 'mid', 'low'])
        for folder in ['data', 'delete-by-successor']:
            for name in names[1:]:
                self.assertEqual({p.name for p in (self.root / folder / name).iterdir()}, {'settings.json'})
        fresh = self.engine('delete-by-fresh', promote=False)
        self.wait_ha_view_family(fresh, names, 3)
        self.assert_view_hits(fresh, names, ['high', 'mid', 'low'])

    def test_ha_post_task_writer_lock_refusal_has_no_false(self):
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '0'})
        self.assertEqual(self.batch(writer, [{'objectID': 'seed', 'marker': 'accepted'}])[0], 200)
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        # Snapshot capture keeps its writer open. Reopen the same durable tree
        # so the next accepted task must open a cold native writer.
        writer.close()
        writer = self.engine(promote=False, extra_env={'FLAPJACK_HA_PIPELINE': '0'})
        with (self.root / 'data/docs/.tantivy-writer.lock').open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            code, raw, headers = request(writer.base + '/1/indexes/docs/seed', 'DELETE')
            self.assertEqual(code, 503, raw)
            body = json.loads(raw)
            self.assertIsInstance(body['taskID'], int)
            self.assertEqual(body, {'message': 'Index is temporarily unavailable', 'status': 503, 'taskID': body['taskID']})
            headers = {name.lower(): value for name, value in headers.items()}
            self.assertEqual(headers.get('retry-after'), '1')
            self.assertNotEqual(headers.get('x-flapjack-write-ambiguous'), 'false')
        self.assert_acknowledged_documents(self.engine('post-task-fresh'), {'seed': {'marker': 'accepted'}})

    def test_ha_superseded_writer_refusal_is_unambiguous_before_task(self):
        writer = self.engine()
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'marker': 'accepted'}])
        self.assertEqual(code, 200, raw)
        successor = self.engine('header-successor', promote=False)
        self.wait_document(successor, 'seed', {'marker': 'accepted'})
        self.assertEqual(self.promote(successor, 2)[0], 200)
        self.wait_fenced(writer)
        before = self.committed_rows()
        admitted = self.root / 'data/docs/write_admission'
        files = {p.name: p.read_bytes() for p in admitted.glob('*') if p.is_file()}
        for method, path, body in [
            ('POST', '/1/indexes/docs/batch', {'requests': [{'action': 'addObject', 'body': {'objectID': 'refused'}}]}),
            ('PUT', '/1/indexes/docs/refused', {'marker': 'refused'}),
            ('POST', '/1/indexes/docs', {'objectID': 'refused'}),
            ('POST', '/1/indexes/docs/seed/partial', {'marker': 'refused'}),
            ('DELETE', '/1/indexes/docs/seed', None),
            ('POST', '/1/indexes/docs/deleteByQuery', {'filters': 'objectID:seed'}),
        ]:
            with self.subTest(method=method, path=path):
                code, raw, headers = request(writer.base + path, method, body)
                if code == 200:
                    self.stop_for_safety('200 from a stale writer', {'path': path, 'body': raw.decode()})
                self.assertEqual(code, 503, raw)
                self.assertEqual(json.loads(raw), {'message': 'Index is temporarily unavailable', 'status': 503})
                self.assertNotIn('taskID', json.loads(raw))
                headers = {key.lower(): value for key, value in headers.items()}
                self.assertEqual(headers.get('retry-after'), '1')
                self.assertEqual(headers.get('x-flapjack-write-ambiguous'), 'false')
                self.assertEqual(self.committed_rows(), before)
                self.assertEqual({p.name: p.read_bytes() for p in admitted.glob('*') if p.is_file()}, files)
        self.assert_acknowledged_documents(successor, {'seed': {'marker': 'accepted'}})

    def test_ha_created_task_native_commit_failure_never_says_unambiguous(self):
        writer = self.engine(extra_env={'RUST_LOG': 'warn,flapjack::index::write_queue=debug',
            'FLAPJACK_HA_PIPELINE': '0'})
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'marker': 'accepted'}])
        self.assertEqual(code, 200, raw)
        metadata = self.root / 'data/docs/meta.json'
        saved = metadata.with_name('meta.saved-for-header-test')
        self.assertTrue(metadata.is_file())
        metadata.rename(saved)
        metadata.mkdir()  # The real native commit cannot rename over a directory, even as root.
        try:
            code, raw, headers = self.batch(writer, [{'objectID': 'failed-native', 'marker': 'unconfirmed'}])
            self.assertEqual(code, 500, raw)
            trace = Path(writer.log.name).read_text()
            tasks = re.findall(r'\[WQ docs\] received op task=(task_docs_[^\s]+)', trace)
            self.assertGreaterEqual(len(set(tasks)), 2, 'seed and failed native write must have distinct real tasks')
            self.assertIn('[WQ docs] commit error:', trace, 'must fail native commit, not HTTP preflight')
            self.assertNotEqual({key.lower(): value for key, value in headers.items()}.get('x-flapjack-write-ambiguous'), 'false')
        finally:
            metadata.rmdir()
            saved.rename(metadata)
        self.assert_acknowledged_documents(self.engine('native-fault-fresh'), {'seed': {'marker': 'accepted'}})

    def test_ha_authentication_and_authorization_403_do_not_assert_non_admission(self):
        initial = self.engine(enabled=False)
        code, raw, _ = request(initial.base + '/1/keys', 'POST', {
            'acl': ['search'], 'indexes': ['docs'], 'description': 'local header control'})
        self.assertEqual(code, 200, 'restricted fixture key creation failed')
        restricted = json.loads(raw)['key']
        initial.close()
        writer = self.engine()
        for key in ['invalid-local-header-control', restricted]:
            with self.subTest(principal='invalid' if key != restricted else 'search-only'):
                code, raw, headers = request(writer.base + '/1/indexes/docs/batch', 'POST', {
                    'requests': [{'action': 'addObject', 'body': {'objectID': 'auth-refused'}}]},
                    headers={'X-Algolia-API-Key': key})
                self.assertEqual(code, 403, 'authentication/authorization must refuse the write')
                self.assertNotIn('x-flapjack-write-ambiguous', {name.lower(): value for name, value in headers.items()})
                self.assertNotIn('taskID', json.loads(raw))
        self.assertEqual(self.committed_rows(), [])
        self.assertEqual(self.logs(), [])

    def test_ha_acknowledgement_timeout_keeps_ambiguous_true(self):
        writer = self.engine()
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'marker': 'accepted'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        writer.close()
        hold = self.root / 'header-hold-uploader'
        hold.touch()
        writer = self.engine(extra_env={
            'FLAPJACK_HA_ACK_TIMEOUT_MS': '500',
            'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE': str(hold)})
        try:
            code, raw, headers = self.batch(writer, [{'objectID': 'timed-out', 'marker': 'whole'}])
            self.assertEqual(code, 503, raw)
            self.assertEqual({key.lower(): value for key, value in headers.items()}.get('x-flapjack-write-ambiguous'), 'true')
        finally:
            hold.unlink()
        # Observe recovery on this process before reopening: a restart must not
        # conceal an uploader that never resumed after the artificial hold.
        def published_local_write(object_id):
            began = time.monotonic()
            while True:
                rows = [row for row in self.committed_rows()
                        if row['payload'].get('objectID') == object_id]
                if rows:
                    self.assertEqual(len(rows), 1)
                    task = rows[0]['payload']['_flapjack_ha_task']['number']
                    break
                self.assertLess(time.monotonic() - began, 30,
                                f'{object_id} did not reach the local HA log after hold release')
                time.sleep(.02)
            self.wait_settings_published(writer, task)
            print(f'HA recovery {object_id} published after release: {time.monotonic() - began:.3f}s', flush=True)
            return task

        published_local_write('timed-out')
        # A drained backlog is insufficient: this same process must admit and
        # publish a subsequent write before any restart can clear its memory.
        code, raw, headers = self.batch(writer, [{'objectID': 'recovery', 'marker': 'accepted'}])
        if code == 503:
            self.assertEqual({key.lower(): value for key, value in headers.items()}.get('x-flapjack-write-ambiguous'), 'true')
        else:
            self.assertEqual(code, 200, raw)
        recovery_task = published_local_write('recovery')
        if code == 200:
            self.assertEqual(recovery_task, json.loads(raw)['taskID'])
        writer.close()
        # The 500 ms ACK budget belongs only to the held-write experiment.
        # A healthy sentinel uses normal configuration on the same owned data.
        writer = self.engine()
        code, raw, _ = self.batch(writer, [{'objectID': 'sentinel', 'marker': 'accepted'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        self.restore_matches_acks(writer, {'seed': {'marker': 'accepted'},
            'timed-out': {'marker': 'whole'}, 'recovery': {'marker': 'accepted'},
            'sentinel': {'marker': 'accepted'}})
