"""Replacement embeddings are resolved once and replayed without a provider."""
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
        env = {'FLAPJACK_AI_ALLOW_LOCAL_URLS': 'true', **kwargs.pop('extra_env', {})}
        return self.engine(folder, extra_env=env, **kwargs)

    def vector_setup(self, extra_env=None):
        provider = EmbeddingProvider()
        self.addCleanup(provider.close)
        initial = self.vector_engine()
        initial.process.kill()
        initial.process.wait()
        # The HA HTTP policy still refuses embedder configuration. Seed the
        # configured-index fixture, then exercise all document effects via HTTP.
        settings = self.root / 'data/docs/settings.json'
        value = json.loads(settings.read_text()) if settings.exists() else {}
        value['embedders'] = {'default': provider.config()}
        settings.write_text(json.dumps(value))
        writer = self.vector_engine(extra_env=extra_env or {})
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        self.assertEqual(self.vector_batch(writer, [{'objectID': 'old', 'title': 'old-title',
                         '_vectors': {'default': [0.0, 1.0, 0.0]}}])[0], 200)
        records = [{'objectID': 'manual', 'title': 'manual-title',
                    '_vectors': {'default': [1.0, 0.0, 0.0]}},
                   {'objectID': 'automatic', 'title': 'automatic-title'}]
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
        self.assertEqual(provider.documents, ['automatic-title'])
        self.assertEqual(provider.refused_documents, [], 'replay called the document embedder')

    def test_ha_replace_commit_preserves_manual_and_automatic_vectors_writer(self):
        writer, provider, _ = self.vector_setup()
        provider.allow_documents = False
        self.assertEqual(self.vector_commit(writer, 'vectors', 1)[0], 200)
        self.assert_replacement_vectors(writer, provider)

    def test_ha_replace_commit_preserves_manual_and_automatic_vectors_follower(self):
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

    def test_ha_replace_commit_preserves_manual_and_automatic_vectors_restore(self):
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
        self.assertEqual(provider.documents, ['automatic-title'])
        self.assertEqual(provider.refused_documents, [])

    def test_ha_replace_vectors_restore_keeps_best_effort_upsert_semantics(self):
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
        self.assertTrue(refused)
        writer.process.kill()
        writer.process.wait()
        fresh = self.vector_engine('best-effort-restored', promote=False)
        self.assert_acknowledged_documents(fresh, {'automatic': {'title': changed['title']}})
        result = self.vector_query(fresh)
        self.assertEqual({hit['objectID'] for hit in result['hits']}, {'manual', 'automatic'}, result)
        # Ordinary best-effort upserts retain their existing replay attempt.
        # The staged replacement tests separately require zero document calls.
        self.assertEqual(provider.documents, calls + [changed['title']])
        self.assertEqual(provider.refused_documents, refused + [changed['title']])

    def test_ha_replace_vectors_provider_failure_has_no_row_and_same_bytes_retry(self):
        writer, provider, _ = self.vector_setup()
        provider.allow_documents = False
        records = [{'objectID': 'retry', 'title': 'retry-title'}]
        before = self.logs()
        code, raw, _ = self.vector_stage(writer, 'retry-vectors', 0, records)
        self.assertEqual(code, 503, raw)
        self.assertEqual(self.logs(), before)
        self.assert_acknowledged_documents(writer, {'old': {'title': 'old-title'}})
        provider.allow_documents = True
        self.assertEqual(self.vector_stage(writer, 'retry-vectors', 0, records)[0], 200)
        provider.allow_documents = False
        self.assertEqual(self.vector_commit(writer, 'retry-vectors', 1)[0], 200)
        result = self.vector_query(writer)
        self.assertEqual([hit['objectID'] for hit in result['hits']], ['retry'], result)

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
        self.assertEqual(provider.documents, ['automatic-title'])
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
