"""HA replacement stores supplied vectors and never calls a provider."""
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from step1_probe import api, request


class EmbeddingProvider:
    def __init__(self):
        self.documents = []
        self.refused_documents = []
        self.allow_documents = True
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                text = json.loads(self.rfile.read(int(self.headers['Content-Length'])))['input']
                if text != 'semantic-probe':
                    owner.documents.append(text)
                    if not owner.allow_documents:
                        owner.refused_documents.append(text)
                        self.send_response(503)
                        self.end_headers()
                        return
                raw = json.dumps({'embedding': [1.0, 0.0, 0.0]}).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()

    def config(self):
        return {'source': 'rest', 'url': f'http://127.0.0.1:{self.server.server_port}/embed',
                'request': {'input': '{{text}}'}, 'response': {'embedding': '{{embedding}}'},
                'dimensions': 3, 'documentTemplate': '{{doc.title}}'}


class ReplaceVectorCases:
    def vector_published(self, engine, response):
        if response[0] == 200:
            self.wait_settings_published(engine, json.loads(response[1])['taskID'])
        return response

    def vector_batch(self, engine, documents):
        return self.vector_published(engine, self.batch(engine, documents))

    def vector_stage(self, engine, identity, part, records):
        return self.vector_published(engine, self.replace_stage_call(engine, identity, part, records))

    def vector_commit(self, engine, identity, parts):
        return self.vector_published(engine, self.replace_commit_call(engine, identity, parts))

    def vector_engine(self, folder='data', **kwargs):
        env = {'FLAPJACK_AI_ALLOW_LOCAL_URLS': 'true', 'FLAPJACK_HA_TEST_QUERY_VECTOR': '[1,0,0]', **kwargs.pop('extra_env', {})}
        return self.engine(folder, extra_env=env, **kwargs)

    def vector_setup(self, extra_env=None):
        provider = EmbeddingProvider()
        self.addCleanup(provider.close)
        initial = self.vector_engine()
        initial.process.kill()
        initial.process.wait()
        # Seed the configured userProvided fixture, then exercise document
        # effects and their publication through HTTP.
        settings = self.root / 'data/docs/settings.json'
        value = json.loads(settings.read_text()) if settings.exists() else {}
        value['embedders'] = {'default': {'source':'userProvided','dimensions':3}}
        settings.write_text(json.dumps(value))
        writer = self.vector_engine(extra_env=extra_env or {})
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        self.assertEqual(self.vector_batch(writer, [{'objectID': 'old', 'title': 'old-title',
                         '_vectors': {'default': [0.0, 1.0, 0.0]}}])[0], 200)
        records = [{'objectID': 'manual', 'title': 'manual-title',
                    '_vectors': {'default': [1.0, 0.0, 0.0]}},
                   {'objectID': 'automatic', 'title': 'automatic-title', '_vectors': {'default': [1., 0., 0.]}}]
        self.assertEqual(self.vector_stage(writer, 'vectors', 0, records)[0], 200)
        before = list(provider.documents)
        self.assertEqual(self.vector_stage(writer, 'vectors', 0, records)[0], 200)
        self.assertEqual(provider.documents, before, 'retry embedded again')
        return writer, provider, records

    def vector_query(self, engine):
        return api(engine.base, '/1/indexes/docs/query', 'POST', {
            'query': 'semantic-probe', 'hybrid': {'embedder': 'default', 'semanticRatio': 1},
            'hitsPerPage': 1000})

    def assert_replacement_vectors(self, engine, provider):
        # Check accepted records separately from the known missing-vector defect.
        self.assert_acknowledged_documents(engine, {
            'manual': {'title': 'manual-title'}, 'automatic': {'title': 'automatic-title'}})
        result = self.vector_query(engine)
        self.assertEqual({hit['objectID'] for hit in result['hits']}, {'manual', 'automatic'}, result)
        self.assertFalse(result.get('message'), result)
        self.assertEqual(provider.documents, [])
        self.assertEqual(provider.refused_documents, [], 'replay called the document embedder')

    def test_ha_one_stage_sqlite_failure_keeps_visible_write_uncertain(self):
        import concurrent.futures
        gate = self.root / 'refused-task-sync'
        writer, _, _ = self.vector_setup({
            'FLAPJACK_HA_PIPELINE': '0',
            'FLAPJACK_HA_TEST_TASK_SYNC_GATE': str(gate),
            'TOKIO_WORKER_THREADS': '4'})
        journal = self.root / 'data/docs/version_store/versions.sqlite3-journal'
        backup = journal.with_suffix('.owned-backup')
        gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            write = pool.submit(self.batch, writer, [{
                'objectID': 'visible', 'title': 'new-title', '_vectors': {'default': [1., 0., 0.]}}])
            try:
                self.cache_checkpoint(gate.with_suffix('.reached'), 'write did not reach the task transaction')
                # This is the existing invariant: coherent searches never wait
                # on a write's task-table sync, even before that sync succeeds.
                query = pool.submit(self.vector_query, writer)
                visible = query.result(timeout=2)
                self.assertEqual({hit['objectID'] for hit in visible['hits']}, {'old', 'visible'})
                rows = [row for row in self.committed_rows() if row['op_type'] == 'upsert'
                        and row['payload'].get('objectID') == 'visible']
                self.assertEqual(len(rows), 1, 'one real task owns the visible effect')
                number = rows[0]['payload']['_flapjack_ha_task']['number']
                self.assertGreater(number, 0)
                self.assertTrue(journal.is_file(), 'fault must target the actual open DELETE journal')
                journal.rename(backup)
                journal.mkdir()  # SQLite cannot delete its journal at COMMIT.
            finally:
                gate.with_suffix('.release').write_text('release')
            code, raw, headers = write.result(timeout=20)
        task_code, task_raw, _ = request(writer.base+f'/1/indexes/docs/task/{number}')
        search_code, search_raw, search_headers = request(writer.base+'/1/indexes/docs/query', 'POST', {
            'query': '', 'hitsPerPage': 1000})
        self.assertEqual(search_code, 503, search_raw)
        self.assertEqual(json.loads(search_raw), {'message': 'Index is temporarily unavailable', 'status': 503})
        self.assertEqual({k.lower(): v for k, v in search_headers.items()}.get('retry-after'), '1')
        self.measurements['one_stage_sql_refusal'] = {'write_status': code, 'task_status': task_code}
        # Repair only after the process has released the failed transaction.
        # Keep its exact journal for ordinary startup recovery, never edit data.
        writer.close()
        if journal.is_dir():
            journal.rmdir()
        if backup.exists():
            backup.rename(journal)
        restarted = self.vector_engine(extra_env={'FLAPJACK_HA_PIPELINE': '0'})
        self.assert_acknowledged_documents(restarted, {'old': {'title': 'old-title'}})
        self.assert_acknowledged_documents(restarted, {'visible': {'title': 'new-title'}})
        recovered = api(restarted.base, '/1/indexes/docs/query', 'POST', {'query': '', 'hitsPerPage': 1000})
        self.assertEqual({hit['objectID']: hit['title'] for hit in recovered['hits']},
                         {'old': 'old-title', 'visible': 'new-title'}, recovered)
        self.wait_settings_published(restarted, number)
        self.assertEqual(code, 503, raw)
        self.assertEqual({k.lower():v for k,v in headers.items()}.get('x-flapjack-write-ambiguous'), 'true')
        error_body = json.loads(raw)
        self.assertEqual(set(error_body), {'taskID', 'message', 'status'}, raw)
        self.assertEqual(error_body['taskID'], number, raw)
        self.assertEqual(error_body['status'], 503, raw)
        self.assertTrue(error_body['message'], raw)
        self.assertNotIn('retry-after', {k.lower(): v for k, v in headers.items()})
        self.assertEqual(task_code, 200, task_raw)
        self.assertEqual(json.loads(task_raw)['status'], 'notPublished')

    def task_sync_does_not_hold_hybrid_record_snapshot(self, pipeline):
        import concurrent.futures
        gate = self.root / 'task-sync'
        writer, _, _ = self.vector_setup({
            'FLAPJACK_HA_PIPELINE': str(pipeline),
            'FLAPJACK_HA_TEST_TASK_SYNC_GATE': str(gate),
            'TOKIO_WORKER_THREADS': '4'})
        gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            pending = pool.submit(self.vector_batch, writer, [
                {'objectID': 'new', 'title': 'new-title', '_vectors': {'default': [1., 0., 0.]}}])
            try:
                deadline = time.monotonic() + 20
                while not gate.with_suffix('.reached').exists():
                    if pending.done():
                        self.fail('write did not reach task-sync checkpoint: '+str(pending.result()))
                    self.assertLess(time.monotonic(), deadline, 'task sync checkpoint not reached')
                    time.sleep(.005)
                query = pool.submit(self.vector_query, writer)
                try:
                    result = query.result(timeout=2)
                except concurrent.futures.TimeoutError:
                    self.fail('hybrid search waited on the task-store sync')
                expected = {'old'} if pipeline else {'old', 'new'}
                self.assertEqual({hit['objectID'] for hit in result['hits']}, expected, result)
                self.assertFalse(gate.with_suffix('.release').exists())
            finally:
                gate.with_suffix('.release').write_text('release')
            self.assertEqual(pending.result(timeout=20)[0], 200)
        self.assertEqual({hit['objectID'] for hit in self.vector_query(writer)['hits']}, {'old', 'new'})

    def test_pipeline6_task_sync_does_not_hold_hybrid_record_snapshot(self):
        self.task_sync_does_not_hold_hybrid_record_snapshot(1)

    def test_pipeline6_one_stage_task_sync_does_not_hold_hybrid_record_snapshot(self):
        self.task_sync_does_not_hold_hybrid_record_snapshot(0)

    def test_ha_replace_commit_preserves_supplied_vectors_writer(self):
        writer, provider, _ = self.vector_setup()
        provider.allow_documents = False
        self.assertEqual(self.vector_commit(writer, 'vectors', 1)[0], 200)
        self.assert_replacement_vectors(writer, provider)

    def test_ha_replace_commit_preserves_supplied_vectors_follower(self):
        writer, provider, _ = self.vector_setup()
        follower = self.vector_engine('vector-follower', promote=False)
        self.wait_replacement_parts('vector-follower', self.replacement_parts('data'))
        provider.allow_documents = False
        self.assertEqual(self.vector_commit(writer, 'vectors', 1)[0], 200)
        deadline = time.monotonic() + 10
        while set(self.replacement_contents(follower)) != {'manual', 'automatic'}:
            self.assertLess(time.monotonic(), deadline, 'follower did not replay the commit')
            time.sleep(.01)
        self.assert_replacement_vectors(follower, provider)

    def test_ha_replace_commit_preserves_supplied_vectors_restore(self):
        writer, provider, _ = self.vector_setup()
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        provider.allow_documents = False
        self.assertEqual(self.vector_commit(writer, 'vectors', 1)[0], 200)
        writer.process.kill()
        writer.process.wait()
        fresh = self.vector_engine('vector-fresh', promote=False)
        self.assert_replacement_vectors(fresh, provider)

    def test_ha_replace_vectors_snapshot_baseline_keeps_normal_tail(self):
        writer, provider, _ = self.vector_setup()
        provider.allow_documents = False
        self.assertEqual(self.vector_commit(writer, 'vectors', 1)[0], 200)
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        tail = {'objectID': 'tail', 'title': 'tail-title', '_vectors': {'default': [1., 0., 0.]}}
        self.assertEqual(self.vector_batch(writer, [tail])[0], 200)
        self.assertEqual(self.vector_published(writer, request(writer.base + '/1/indexes/docs/manual', 'DELETE'))[0], 200)
        writer.process.kill()
        writer.process.wait()
        for folder, promote in [('data', True), ('tail-restored', False)]:
            copy = self.vector_engine(folder, promote=promote)
            self.assert_acknowledged_documents(copy, {'automatic': {'title': 'automatic-title'},
                                                       'tail': {'title': 'tail-title'}})
            self.assertEqual(set(self.replacement_contents(copy)), {'automatic', 'tail'})
            result = self.vector_query(copy)
            self.assertEqual({hit['objectID'] for hit in result['hits']}, {'automatic', 'tail'}, result)
        self.assertEqual(provider.documents, [])
        self.assertEqual(provider.refused_documents, [])

    def test_ha_replace_vectors_restore_keeps_vector_on_vectorless_upsert(self):
        writer, provider, _ = self.vector_setup()
        self.assertEqual(self.vector_commit(writer, 'vectors', 1)[0], 200)
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        provider.allow_documents = False
        changed = {'objectID': 'automatic', 'title': 'provider-unavailable-title'}
        self.assertEqual(self.vector_batch(writer, [changed])[0], 200)
        expected = self.vector_query(writer)
        self.assertEqual({hit['objectID'] for hit in expected['hits']}, {'manual', 'automatic'}, expected)
        self.assert_acknowledged_documents(writer, {'automatic': {'title': changed['title']}})
        calls = list(provider.documents)
        refused = list(provider.refused_documents)
        self.assertEqual(refused, [])
        writer.process.kill()
        writer.process.wait()
        fresh = self.vector_engine('best-effort-restored', promote=False)
        self.assert_acknowledged_documents(fresh, {'automatic': {'title': changed['title']}})
        result = self.vector_query(fresh)
        self.assertEqual({hit['objectID'] for hit in result['hits']}, {'manual', 'automatic'}, result)
        self.assertEqual(provider.documents, calls)
        self.assertEqual(provider.refused_documents, refused)

    def test_ha_replace_vectors_provider_configuration_refused_without_a_row(self):
        writer, provider, _ = self.vector_setup()
        before = self.logs()
        writer.process.kill(); writer.process.wait()
        settings = self.root/'data/docs/settings.json'
        original = settings.read_bytes()
        value = json.loads(original)
        value['embedders'] = {'default': provider.config()}
        settings.write_text(json.dumps(value))
        held = None
        try:
            held = self.vector_engine(promote=False)
            status = self.status(held)
            self.assertEqual(status['role'], 'writer', status)
            self.assertEqual(status['state'], 'needs_rebuild', status)
            self.assertIn('userProvided', status['held'])
            self.assertEqual(self.vector_stage(held, 'must-refuse', 0, [
                {'objectID':'refused', 'title':'must-not-embed', '_vectors':{'default':[1.,0.,0.]}}
            ])[0], 503)
            self.assertEqual(self.logs(), before)
            self.assertEqual(provider.documents, [])
        finally:
            if held is not None:
                held.close()
            settings.write_bytes(original)
        recovered = self.vector_engine()
        records = [{'objectID':'retry', 'title':'retry-title', '_vectors':{'default':[1.,0.,0.]}}]
        self.assertEqual(self.vector_stage(recovered,'retry-vectors',0,records)[0],200)
        self.assertEqual(self.vector_commit(recovered,'retry-vectors',1)[0],200)
        result = self.vector_query(recovered)
        self.assertEqual([hit['objectID'] for hit in result['hits']],['retry'],result)

    def test_ha_replace_stage_vectors_are_positional_and_promotion_does_not_embed(self):
        writer, provider, _ = self.vector_setup()
        records = [
            {'objectID': 'duplicate', 'title': 'first', '_vectors': {'default': [1., 0., 0.]}},
            {'objectID': 'duplicate', 'title': 'last', '_vectors': {'default': [0., 1., 0.]}},
            {'objectID': 'anchor', 'title': 'anchor', '_vectors': {'default': [.75, .25, 0.]}}]
        self.assertEqual(self.vector_stage(writer, 'positional', 0, records)[0], 200)
        row = self.replacement_rows()[-1]
        normalized = [{'_id': record['objectID'], **{key: value for key, value in record.items()
                                                    if key != 'objectID'}} for record in records]
        self.assertEqual(row['payload']['records'], normalized)
        self.assertEqual(row['payload']['vectors'], [record['_vectors'] for record in records])
        before = self.logs()
        provider.allow_documents = False
        self.assertEqual(self.vector_stage(writer, 'positional', 0, records)[0], 200)
        self.assertEqual(self.logs(), before)
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        writer.process.kill()
        writer.process.wait()
        promoted = self.vector_engine('vector-promoted')
        self.assertEqual(self.vector_commit(promoted, 'positional', 1)[0], 200)
        self.assert_acknowledged_documents(promoted, {'duplicate': {'title': 'last'},
                                                      'anchor': {'title': 'anchor'}})
        result = self.vector_query(promoted)
        self.assertEqual([hit['objectID'] for hit in result['hits']], ['anchor', 'duplicate'], result)
        self.assertEqual(provider.documents, [])
        self.assertEqual(provider.refused_documents, [])

    def replacement_vectors_crash(self, phase):
        import concurrent.futures
        gate = self.root / 'vector-commit'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(gate),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': phase,
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(self.replace_commit_call, writer, 'vectors', 1)
            deadline = time.monotonic() + 20
            while not gate.with_suffix('.reached').exists():
                if pending.done():
                    self.assertIn(pending.result()[0], (200, 503), pending.result())
                self.assertLess(time.monotonic(), deadline, 'vector commit checkpoint not reached')
                time.sleep(.01)
            writer.process.kill()
            writer.process.wait()
            accepted_task = None
            try:
                response = pending.result(timeout=10)
                if response[0] == 200:
                    accepted_task = json.loads(response[1])['taskID']
                else:
                    self.assertEqual(response[0], 503, response)
            except (OSError, ConnectionError):
                pass
        restarted = self.vector_engine()
        self.assertEqual(self.vector_commit(restarted, 'vectors', 1)[0], 200)
        if accepted_task is not None:
            self.wait_settings_published(restarted, accepted_task)
        self.assert_replacement_vectors(restarted, provider)
        self.assertEqual(len(self.replacement_commit_rows()), 1)

    def test_ha_replace_vectors_crash_before_native_commit(self):
        self.replacement_vectors_crash('before_commit')

    def test_ha_replace_vectors_crash_after_native_commit(self):
        self.replacement_vectors_crash('after_commit')

    def test_ha_replace_vectors_crash_after_watermark(self):
        self.replacement_vectors_crash('after_watermark')

    def test_ha_replace_vectors_semantic_query_waits_for_one_record_generation(self):
        import concurrent.futures
        gate = self.root / 'vector-publication'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(gate),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': 'after_reader_before_vectors',
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        self.assertEqual([hit['objectID'] for hit in self.vector_query(writer)['hits']], ['old'])
        gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            pending = pool.submit(self.replace_commit_call, writer, 'vectors', 1)
            try:
                deadline = time.monotonic() + 20
                while not gate.with_suffix('.reached').exists():
                    if pending.done():
                        self.assertIn(pending.result()[0], (200, 503), pending.result())
                    self.assertLess(time.monotonic(), deadline, 'reader/vector publication checkpoint not reached')
                    time.sleep(.01)
                query = pool.submit(self.vector_query, writer)
                try:
                    early = query.result(timeout=1)
                except concurrent.futures.TimeoutError:
                    early = None
            finally:
                gate.with_suffix('.release').write_text('release')
            response = pending.result(timeout=20)
            self.assertEqual(response[0], 200)
            self.vector_published(writer, response)
            result = query.result(timeout=10)
        self.assertIsNone(early, 'semantic query crossed an incomplete publication: ' + repr(early))
        self.assertEqual({hit['objectID'] for hit in result['hits']}, {'manual', 'automatic'}, result)

    def test_ha_replace_vectors_query_lock_survives_snapshot_queue_recreation(self):
        import concurrent.futures
        query_gate = self.root / 'query-snapshot'
        commit_gate = self.root / 'recreated-queue'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_TEST_QUERY_RECORD_SNAPSHOT_GATE': str(query_gate),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(commit_gate),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': 'after_reader_before_vectors',
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        query_gate.with_suffix('.armed').write_text('arm')
        pending = None
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            query = pool.submit(self.vector_query, writer)
            try:
                deadline = time.monotonic() + 20
                while not query_gate.with_suffix('.reached').exists():
                    self.assertFalse(query.done(), query.result() if query.done() else '')
                    self.assertLess(time.monotonic(), deadline, 'query did not acquire its snapshot')
                    time.sleep(.01)
                # Quiesce drains/removes the old writer and clears its cached
                # Index while the semantic request still owns its read guard.
                api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
                commit_gate.with_suffix('.armed').write_text('arm')
                pending = pool.submit(self.replace_commit_call, writer, 'vectors', 1)
                deadline = time.monotonic() + 20
                while not commit_gate.with_suffix('.before_publication.seen').exists():
                    if pending.done():
                        self.assertIn(pending.result()[0], (200, 503), pending.result())
                    self.assertLess(time.monotonic(), deadline, 'new queue did not attempt publication')
                    time.sleep(.01)
                deadline = time.monotonic() + 2
                while not commit_gate.with_suffix('.reached').exists() and time.monotonic() < deadline:
                    time.sleep(.01)
                query_gate.with_suffix('.release').write_text('release')
                result = query.result(timeout=10)
            finally:
                query_gate.with_suffix('.release').write_text('release')
                commit_gate.with_suffix('.release').write_text('release')
            if pending is not None:
                response = pending.result(timeout=20)
                self.assertEqual(response[0], 200)
                self.vector_published(writer, response)
        self.assertEqual([hit['objectID'] for hit in result['hits']], ['old'], result)
        self.assert_replacement_vectors(writer, provider)

    def cache_read_calls(self):
        return [
            ('hybrid', '/1/indexes/docs/query', {
                'query': 'semantic-probe', 'hybrid': {'embedder': 'default', 'semanticRatio': 1},
                'hitsPerPage': 10}),
            ('looking-similar', '/1/indexes/*/recommendations', {'requests': [{
                'indexName': 'docs', 'model': 'looking-similar', 'objectID': 'manual',
                'threshold': 0, 'analytics': False}]})]

    def cache_checkpoint(self, path, description):
        deadline = time.monotonic() + 20
        while not path.exists():
            self.assertLess(time.monotonic(), deadline, description)
            time.sleep(.01)

    def cache_read_unavailable(self, response):
        code, raw, headers = response
        self.assertEqual(code, 503, raw)
        self.assertIn('retry-after', {key.lower(): value for key, value in headers.items()})

    def cache_failure_fresh_restore(self, writer):
        import shutil
        writer.process.kill()
        writer.process.wait()
        shutil.rmtree(self.root / 'data')
        restored = self.vector_engine('cache-failure-fresh')
        self.assert_acknowledged_documents(restored, {'old': {'title': 'old-title'}})
        self.assertEqual([hit['objectID'] for hit in self.vector_query(restored)['hits']], ['old'])

    def test_ha_no_vector_reads_keep_fallback(self):
        initial = self.vector_engine()
        initial.close()
        settings = self.root / 'data/docs/settings.json'
        value = json.loads(settings.read_text())
        value['embedders'] = {'default': {'source': 'userProvided', 'dimensions': 3}}
        settings.write_text(json.dumps(value))
        writer = self.vector_engine()
        self.assertEqual(self.vector_batch(writer, [
            {'objectID': 'manual', 'title': 'semantic-probe keyword'},
            {'objectID': 'automatic', 'title': 'semantic-probe keyword'}])[0], 200)
        for kind, path, body in self.cache_read_calls():
            with self.subTest(kind=kind):
                code, raw, _ = request(writer.base + path, 'POST', body)
                self.assertEqual(code, 200, raw)
                result = json.loads(raw)
                if kind == 'hybrid':
                    self.assertEqual({hit['objectID'] for hit in result['hits']}, {'manual', 'automatic'})
                    self.assertIn('Falling back to keyword search', result['message'])
                else:
                    self.assertEqual([hit['objectID'] for hit in result['results'][0]['hits']], ['automatic'])

    def test_ha_held_vector_reads_are_retryable(self):
        # Existing serving-health baseline; the in-flight controls below are
        # the failure-first proofs for holds racing admitted reads.
        import concurrent.futures
        gate = self.root / 'cache-held'
        late = self.root / 'cache-held-uncertain'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(gate),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': 'never-wait',
            'FLAPJACK_HA_TEST_METADATA_UNCERTAIN_GATE': str(late),
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        gate.with_suffix('.armed').write_text('arm')
        late.with_suffix('.armed').write_text('arm')
        gate.with_suffix('.after_reader_before_vectors.seen').mkdir()
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            commit = pool.submit(self.replace_commit_call, writer, 'vectors', 1)
            try:
                self.cache_checkpoint(late.with_suffix('.reached'), 'uncertainty cleanup did not park')
                deadline = time.monotonic() + 20
                while self.status(writer)['state'] != 'needs_rebuild':
                    self.assertLess(time.monotonic(), deadline, 'failed publication did not hold')
                    time.sleep(.01)
                for kind, path, body in self.cache_read_calls():
                    with self.subTest(kind=kind):
                        self.cache_read_unavailable(request(writer.base + path, 'POST', body))
                # The publication already held this generation. Keep cleanup
                # parked so the client waiter observes that retryable refusal,
                # before a completed task without a certificate can return 500.
                code, raw, headers = commit.result(timeout=20)
                self.assertEqual(code, 503, raw)
                headers = {key.lower(): value for key, value in headers.items()}
                self.assertEqual(headers.get('x-flapjack-write-ambiguous'), 'true')
                self.assertNotIn('retry-after', headers)
                self.assertEqual(json.loads(raw)['status'], 503)
            finally:
                late.with_suffix('.release').write_text('continue')
        self.cache_failure_fresh_restore(writer)

    def test_ha_failed_vector_publication_releases_parked_reader_with_503(self):
        import concurrent.futures
        publication = self.root / 'cache-publication'
        late = self.root / 'cache-late-cleanup'
        query_gate = self.root / 'cache-query'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(publication),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': 'after_reader_before_vectors',
            'FLAPJACK_HA_TEST_METADATA_UNCERTAIN_GATE': str(late),
            'FLAPJACK_HA_TEST_QUERY_RECORD_SNAPSHOT_GATE': str(query_gate),
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        records = [
            {'objectID': 'old', 'title': 'replacement', '_vectors': {'default': [1., 0., 0.]}},
            {'objectID': 'new', 'title': 'replacement', '_vectors': {'default': [0., 1., 0.]}}]
        self.assertEqual(self.vector_stage(writer, 'cache-window', 0, records)[0], 200)
        for gate in (publication, late, query_gate):
            gate.with_suffix('.armed').write_text('arm')
        query_gate.with_suffix('.release').write_text('continue')
        response = None
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            commit = pool.submit(self.replace_commit_call, writer, 'cache-window', 1)
            try:
                self.cache_checkpoint(publication.with_suffix('.reached'), 'publication did not hold its write guard')
                _, path, body = self.cache_read_calls()[0]
                query = pool.submit(request, writer.base + path, 'POST', body)
                self.cache_checkpoint(query_gate.with_suffix('.waiting'), 'hybrid query did not wait on the write guard')
                publication.with_suffix('.refuse').write_text('refuse')
                publication.with_suffix('.release').write_text('continue')
                self.cache_checkpoint(late.with_suffix('.reached'), 'late cleanup was not parked')
                # The old cleanup is still parked. Only cleanup under the write
                # guard can make this reader see the held-generation refusal.
                response = query.result(timeout=10)
                # Keep cleanup parked until the held-generation waiter refuses.
                # Releasing it first races that 503 against a completed task
                # without a row certificate (which can return 500).
                self.assertEqual(commit.result(timeout=20)[0], 503)
            finally:
                publication.with_suffix('.release').write_text('continue')
                late.with_suffix('.release').write_text('continue')
                query_gate.with_suffix('.release').write_text('continue')
        self.measurements['parked_vector_failure'] = {
            'status': response[0], 'body': json.loads(response[1])}
        self.cache_failure_fresh_restore(writer)
        self.cache_read_unavailable(response)

    def test_ha_vector_lookup_rechecks_a_hold_after_read_admission(self):
        import concurrent.futures
        gate = self.root / 'cache-inflight-lookup'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_TEST_VECTOR_LOOKUP_GATE': str(gate), 'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        follower = self.vector_engine('cache-fencing-follower', promote=False)
        self.wait_document(follower, 'old', {'title': 'old-title'})
        gate.with_suffix('.armed').write_text('arm')
        responses = []
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            calls = self.cache_read_calls()
            calls[1][2]['requests'][0]['objectID'] = 'old'
            pending = [pool.submit(request, writer.base + path, 'POST', body)
                       for _, path, body in calls]
            try:
                for kind, _, _ in calls:
                    self.cache_checkpoint(gate.with_suffix('.' + kind + '.reached'), kind + ' did not reach vector lookup')
                code, raw, _ = self.promote(follower, 2)
                self.assertEqual(code, 200, raw)
                code, raw, _ = self.batch(writer, [{'objectID': 'must-not-ack', 'marker': 'stale'}])
                if code == 200:
                    self.stop_for_safety('stale writer accepted write', {'body': raw.decode()})
                self.assertEqual(code, 503, raw)
                deadline = time.monotonic() + 20
                while self.status(writer)['state'] != 'needs_rebuild':
                    self.assertLess(time.monotonic(), deadline, 'stale generation did not hold')
                    time.sleep(.01)
                gate.with_suffix('.release').write_text('continue')
                responses = [future.result(timeout=10) for future in pending]
            finally:
                gate.with_suffix('.release').write_text('continue')
        self.assert_acknowledged_documents(follower, {'old': {'title': 'old-title'}})
        for (kind, _, _), response in zip(calls, responses):
            with self.subTest(kind=kind):
                self.cache_read_unavailable(response)

    def test_ha_panicked_vector_publication_releases_parked_reader_with_503(self):
        import concurrent.futures
        publication = self.root / 'cache-publication-panic'
        query_gate = self.root / 'cache-panic-query'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(publication),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': 'after_reader_before_vectors',
            'FLAPJACK_HA_TEST_QUERY_RECORD_SNAPSHOT_GATE': str(query_gate),
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        for gate in (publication, query_gate):
            gate.with_suffix('.armed').write_text('arm')
        query_gate.with_suffix('.release').write_text('continue')
        response = None
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            commit = pool.submit(self.replace_commit_call, writer, 'vectors', 1)
            try:
                self.cache_checkpoint(publication.with_suffix('.reached'), 'publication did not hold its write guard')
                _, path, body = self.cache_read_calls()[0]
                query = pool.submit(request, writer.base + path, 'POST', body)
                self.cache_checkpoint(query_gate.with_suffix('.waiting'), 'hybrid query did not wait on the write guard')
                publication.with_suffix('.panic').write_text('panic')
                publication.with_suffix('.release').write_text('continue')
                response = query.result(timeout=10)
            finally:
                publication.with_suffix('.release').write_text('continue')
                query_gate.with_suffix('.release').write_text('continue')
            self.assertEqual(commit.result(timeout=20)[0], 503)
        self.measurements['parked_vector_panic'] = {
            'status': response[0], 'body': json.loads(response[1])}
        self.cache_failure_fresh_restore(writer)
        self.cache_read_unavailable(response)

    def test_ha_one_stage_vector_cache_lookup_rechecks_hold_before_fallback(self):
        import concurrent.futures
        gate = self.root / 'cache-lookup-health-window'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_PIPELINE': '0',
            'FLAPJACK_HA_TEST_VECTOR_LOOKUP_GATE': str(gate),
            'FLAPJACK_HA_TEST_VECTOR_LOOKUP_PHASE': 'before-record-snapshot',
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        graph = self.root / 'data/docs/vectors/index.usearch'
        backup = graph.with_suffix('.accepted-baseline')
        gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            _, path, body = self.cache_read_calls()[0]
            query = pool.submit(request, writer.base + path, 'POST', body)
            try:
                self.cache_checkpoint(gate.with_suffix('.before-record-snapshot.reached'),
                                      'query did not park before record publication')
                graph.rename(backup)
                graph.mkdir()
                code, raw, _ = self.batch(writer, [{
                    'objectID': 'failed-vector', 'title': 'failed-save',
                    '_vectors': {'default': [0., 1., 0.]}}])
                if code == 200:
                    self.stop_for_safety('write accepted despite refused HA vector save', {'body': raw.decode()})
                self.assertEqual(code, 503, raw)
                self.assertEqual(self.status(writer)['state'], 'needs_rebuild')
            finally:
                gate.with_suffix('.release').write_text('continue')
                if backup.exists():
                    graph.rmdir()
                    backup.rename(graph)
            response = query.result(timeout=10)
        self.measurements['cache_lookup_hold_window'] = {
            'status': response[0], 'body': json.loads(response[1])}
        self.cache_failure_fresh_restore(writer)
        self.cache_read_unavailable(response)

    def vector_restore_records(self, writer, records):
        import shutil
        writer.process.kill()
        writer.process.wait()
        shutil.rmtree(self.root / 'data')
        restored = self.vector_engine('read-boundary-restore')
        self.assert_acknowledged_documents(restored, records)
        return restored

    def test_ha_hybrid_hydration_propagates_a_hold_after_vector_search(self):
        import concurrent.futures
        gate = self.root / 'hybrid-hydration'
        writer, provider, staged = self.vector_setup({
            'FLAPJACK_HA_TEST_VECTOR_LOOKUP_GATE': str(gate),
            'FLAPJACK_HA_TEST_VECTOR_LOOKUP_PHASE': 'hybrid-hydrate',
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        follower = self.vector_engine('hydration-follower', promote=False)
        self.wait_document(follower, 'old', {'title': 'old-title'})
        gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            _, path, body = self.cache_read_calls()[0]
            pending = pool.submit(request, writer.base + path, 'POST', body)
            try:
                self.cache_checkpoint(gate.with_suffix('.hybrid-hydrate.reached'), 'query did not finish vector ranking')
                code, raw, _ = self.promote(follower, 2)
                self.assertEqual(code, 200, raw)
                # A new stage part changes no native records and takes no record
                # publication lock. Its uploader must discover the takeover.
                code, raw, _ = self.replace_stage_call(writer, 'vectors', 1, staged)
                if code == 200:
                    self.stop_for_safety('stale writer accepted replacement stage', {'body': raw.decode()})
                self.assertEqual(code, 503, raw)
                deadline = time.monotonic() + 20
                while self.status(writer)['state'] != 'needs_rebuild':
                    self.assertLess(time.monotonic(), deadline, 'stale generation did not hold')
                    time.sleep(.01)
            finally:
                gate.with_suffix('.release').write_text('continue')
            response = pending.result(timeout=10)
        self.assert_acknowledged_documents(follower, {'old': {'title': 'old-title'}})
        self.measurements['held_vector_hydration'] = {'status': response[0], 'body': json.loads(response[1])}
        self.cache_read_unavailable(response)

    def test_ha_looking_similar_ranking_and_hydration_share_a_snapshot(self):
        import concurrent.futures
        publication = self.root / 'looking-publication'
        query_gate = self.root / 'looking-query'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(publication),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': 'after_reader_before_vectors',
            'FLAPJACK_HA_TEST_VECTOR_LOOKUP_GATE': str(query_gate),
            'FLAPJACK_HA_TEST_VECTOR_LOOKUP_PHASE': 'looking-hydrate',
            'FLAPJACK_HA_TEST_QUERY_RECORD_SNAPSHOT_GATE': str(query_gate),
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        old = [
            {'objectID': 'seed', 'title': 'old-seed', '_vectors': {'default': [1., 0., 0.]}},
            {'objectID': 'neighbor', 'title': 'old-neighbor', '_vectors': {'default': [1., 0., 0.]}},
            {'objectID': 'other', 'title': 'old-other', '_vectors': {'default': [0., 1., 0.]}}]
        new = [
            {'objectID': 'seed', 'title': 'new-seed', '_vectors': {'default': [1., 0., 0.]}},
            {'objectID': 'neighbor', 'title': 'new-neighbor', '_vectors': {'default': [0., 1., 0.]}},
            {'objectID': 'other', 'title': 'new-other', '_vectors': {'default': [1., 0., 0.]}}]
        self.assertEqual(self.vector_batch(writer, old)[0], 200)
        self.assertEqual(self.vector_stage(writer, 'looking-boundary', 0, new)[0], 200)
        for gate in (publication, query_gate):
            gate.with_suffix('.armed').write_text('arm')
        body = {'requests': [{'indexName': 'docs', 'model': 'looking-similar',
                             'objectID': 'seed', 'threshold': 0, 'maxRecommendations': 1,
                             'analytics': False}]}
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            commit = pool.submit(self.replace_commit_call, writer, 'looking-boundary', 1)
            try:
                self.cache_checkpoint(publication.with_suffix('.reached'), 'replacement did not pause before vector publication')
                query = pool.submit(request, writer.base + '/1/indexes/*/recommendations', 'POST', body)
                deadline = time.monotonic() + 20
                while not (query_gate.with_suffix('.waiting').exists()
                           or query_gate.with_suffix('.looking-hydrate.reached').exists()):
                    self.assertLess(time.monotonic(), deadline, 'recommendation neither waited nor reached hydration')
                    time.sleep(.01)
                if query_gate.with_suffix('.waiting').exists():
                    # The guarded reader resumes only after the replacement is
                    # complete; no negative sleep infers that it was blocked.
                    publication.with_suffix('.release').write_text('continue')
                query_gate.with_suffix('.release').write_text('continue')
                response = query.result(timeout=10)
            finally:
                publication.with_suffix('.release').write_text('continue')
                query_gate.with_suffix('.release').write_text('continue')
            self.assertEqual(commit.result(timeout=20)[0], 200)
        self.assertEqual(response[0], 200, response[1])
        hits = json.loads(response[1])['results'][0]['hits']
        self.assertEqual(len(hits), 1, hits)
        observed = (hits[0]['objectID'], hits[0]['title'])
        self.measurements['looking_snapshot'] = {'object_id': observed[0], 'title': observed[1]}
        self.vector_restore_records(writer, {row['objectID']: {'title': row['title']} for row in new})
        self.assertIn(observed, [('neighbor', 'old-neighbor'), ('other', 'new-other')],
                      'recommendation ranked one generation and hydrated another')

    def test_ha_one_stage_captured_vector_reader_does_not_rank_failed_staging(self):
        import concurrent.futures
        reader_gate = self.root / 'captured-vector-reader'
        writer_gate = self.root / 'staged-vector-writer'
        writer, provider, _ = self.vector_setup({
            'FLAPJACK_HA_PIPELINE': '0',
            'FLAPJACK_HA_TEST_VECTOR_LOOKUP_GATE': str(reader_gate),
            'FLAPJACK_HA_TEST_VECTOR_LOOKUP_PHASE': 'hybrid-after-lookup',
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(writer_gate),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': 'one_stage_vectors_resolved',
            'TOKIO_WORKER_THREADS': '4'})
        provider.allow_documents = False
        accepted = [
            {'objectID': 'old', 'title': 'semantic-probe old', '_vectors': {'default': [1., 0., 0.]}},
            {'objectID': 'other', 'title': 'semantic-probe other', '_vectors': {'default': [.8, .2, 0.]}}]
        self.assertEqual(self.vector_batch(writer, accepted)[0], 200)
        graph = self.root / 'data/docs/vectors/index.usearch'
        backup = graph.with_suffix('.accepted-baseline')
        for gate in (reader_gate, writer_gate):
            gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            _, path, body = self.cache_read_calls()[0]
            body['hitsPerPage'] = 1
            query = pool.submit(request, writer.base + path, 'POST', body)
            write = None
            try:
                self.cache_checkpoint(reader_gate.with_suffix('.hybrid-after-lookup.reached'), 'reader did not capture its cache object')
                graph.rename(backup)
                graph.mkdir()
                write = pool.submit(self.batch, writer, [{
                    'objectID': 'old', 'title': 'semantic-probe failed',
                    '_vectors': {'default': [0., 1., 0.]}}])
                self.cache_checkpoint(writer_gate.with_suffix('.reached'), 'writer did not resolve its vectors')
                # Ranking now uses the object captured before this batch. The
                # batch will fail its real save after this reader has completed.
                reader_gate.with_suffix('.release').write_text('continue')
                response = query.result(timeout=10)
            finally:
                reader_gate.with_suffix('.release').write_text('continue')
                writer_gate.with_suffix('.release').write_text('continue')
                try:
                    if write is not None:
                        code, raw, _ = write.result(timeout=20)
                        if code == 200:
                            self.stop_for_safety('write accepted despite refused HA vector save', {'body': raw.decode()})
                        self.assertEqual(code, 503, raw)
                        self.assertEqual(self.status(writer)['state'], 'needs_rebuild')
                finally:
                    if backup.exists():
                        graph.rmdir()
                        backup.rename(graph)
        self.assertEqual(response[0], 200, response[1])
        hits = json.loads(response[1])['hits']
        self.measurements['captured_staged_vectors'] = {'ids': [hit['objectID'] for hit in hits]}
        self.vector_restore_records(writer, {row['objectID']: {'title': row['title']} for row in accepted})
        self.assertEqual([hit['objectID'] for hit in hits], ['old'],
                         'a reader ranked vectors from the batch that failed')
