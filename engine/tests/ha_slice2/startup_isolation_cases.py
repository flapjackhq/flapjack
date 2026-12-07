"""One damaged HA copy refuses locally while another index keeps serving."""
import hashlib
import io
import json
import os
import shutil
import tarfile
import threading
import time
from step1_probe import api, request, ensure_writer


class StartupIsolationCases:
    def isolation_pair(self, views=False, **engine_options):
        writer = self.engine(**engine_options)
        for tenant in ('docs', 'second'):
            code, raw, _ = self.batch(writer, [{'objectID': 'kept', 'marker': tenant}], tenant=tenant)
            self.assertEqual(code, 200, raw)
            self.wait_settings_published(writer, json.loads(raw)['taskID'], tenant)
        if views:
            task = self.metadata_call(writer, 'PUT', 'settings', {'replicas': ['isolated-view']})
            self.wait_settings_published(writer, task['taskID'])
        return writer

    def isolation_healthy(self, engine):
        code, raw, _ = request(engine.base+'/1/indexes/second/kept')
        if code == 404 or code == 200 and json.loads(raw).get('marker') != 'second':
            self.stop_for_safety('accepted write lost', {'tenant': 'second', 'objectID': 'kept'})
        self.assertEqual(code, 200, raw)
        code, raw, _ = self.batch(engine, [{'objectID': 'after', 'marker': 'healthy'}], tenant='second')
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(engine, json.loads(raw)['taskID'], 'second')
        self.assertEqual(api(engine.base, '/1/indexes/second/after')['marker'], 'healthy')

    def isolation_held(self, engine, view=False):
        status = self.status(engine)
        self.assertEqual(status['state'], 'needs_rebuild', status)
        self.assertFalse(status['writable'], status)
        self.assertTrue(status['held'], status)
        code, raw, _ = self.batch(engine, [{'objectID': 'must-refuse'}])
        self.assertEqual(code, 503, raw)
        if view:
            for index in ('docs', 'isolated-view'):
                code, raw, headers = request(engine.base+f'/1/indexes/{index}/kept')
                self.assertEqual(code, 503, raw)
                self.assertIn('retry-after', {key.lower(): value for key, value in headers.items()})
        self.isolation_healthy(engine)

    def isolation_restart_with_damage(self, kind):
        writer = self.isolation_pair(views=kind in ('view-json', 'view-directory', 'view-policy'))
        writer.process.kill(); writer.process.wait()
        primary = self.root/'data/docs'
        if kind == 'journal':
            (primary/'ha-log-state.json').write_text('{')
        elif kind == 'oplog':
            (primary/'oplog').rename(primary/'retained-oplog')
            (primary/'oplog').write_text('not a directory')
        elif kind == 'suffix':
            segments = sorted((primary/'oplog').glob('segment_*.jsonl'))
            rows = [json.loads(line) for file in segments for line in file.read_text().splitlines() if line]
            row = max(rows, key=lambda row: row['seq'])
            row['seq'] += 1
            row['payload']['_flapjack_ha_task'] = {'number': 'not-an-integer'}
            with segments[-1].open('ab') as output:
                output.write(json.dumps(row).encode()+b'\n')
        elif kind == 'vectors':
            vector_path = primary/'vectors'
            if vector_path.exists():
                vector_path.rename(primary/'retained-vectors')
            if hasattr(os, 'geteuid') and os.geteuid() == 0:
                self.skipTest('permission-denial fixture requires an unprivileged engine process')
            vector_path.mkdir()
            (vector_path/'.tmp-index-usearch-abcdef').write_text('owned interrupted save')
            vector_path.chmod(0)
        elif kind in ('view-json', 'view-directory'):
            file = self.root/'data/isolated-view/settings.json'
            if kind == 'view-json':
                file.write_text('{')
            else:
                file.unlink(); file.mkdir()
        elif kind == 'view-policy':
            file = primary/'settings.json'
            settings = json.loads(file.read_text())
            settings['replicas'] = ['different-unpublished-view']
            file.write_text(json.dumps(settings))
        else:
            self.fail('unknown damage fixture '+kind)
        try:
            resumed = self.engine(promote=False)
            self.isolation_held(resumed, view=kind.startswith('view-'))
        finally:
            if kind == 'vectors':
                vector_path.chmod(0o700)
        return resumed

    def test_ha_held_index_metric_reports_live_memory_count(self):
        writer = self.isolation_pair()
        code, raw, _ = request(writer.base+'/metrics')
        self.assertEqual(code, 200, raw)
        self.assertIn('flapjack_ha_held_indexes 0', raw.decode())
        writer.close()
        (self.root/'data/docs/ha-log-state.json').write_text('{')
        held = self.engine(promote=False)
        self.isolation_held(held)
        code, raw, _ = request(held.base+'/metrics')
        self.assertEqual(code, 200, raw)
        self.assertIn('flapjack_ha_held_indexes 1', raw.decode())

    def test_startup_isolation_corrupt_journal_keeps_other_index_writable(self):
        self.isolation_restart_with_damage('journal')

    def test_startup_isolation_oplog_path_error_keeps_other_index_writable(self):
        self.isolation_restart_with_damage('oplog')

    def test_startup_isolation_invalid_frame_in_local_suffix_keeps_other_index_writable(self):
        self.isolation_restart_with_damage('suffix')

    def test_startup_isolation_vector_cleanup_error_keeps_other_index_writable(self):
        self.isolation_restart_with_damage('vectors')

    def test_startup_isolation_corrupt_view_holds_only_its_family(self):
        self.isolation_restart_with_damage('view-json')

    def test_startup_isolation_unreadable_view_holds_only_its_family(self):
        self.isolation_restart_with_damage('view-directory')

    def test_startup_isolation_invalid_view_policy_holds_only_its_family(self):
        self.isolation_restart_with_damage('view-policy')

    def test_startup_isolation_missing_held_primary_leaves_its_view_unpublished(self):
        writer = self.isolation_pair(views=True)
        snapshot = api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        code, wire, _ = self.remote(snapshot['key']); self.assertEqual(code, 200)
        code, note_wire, _ = self.remote(snapshot['key']+'.json'); self.assertEqual(code, 200)
        writer.process.kill(); writer.process.wait()
        output = io.BytesIO()
        with tarfile.open(fileobj=io.BytesIO(wire), mode='r:gz') as source, tarfile.open(fileobj=output, mode='w:gz') as destination:
            replaced = False
            for info in source:
                body = source.extractfile(info).read() if info.isfile() else None
                if info.name.removeprefix('./') == 'settings.json':
                    settings = json.loads(body)
                    settings['embedders'] = {'bad': {'source': 'openAi', 'apiKey': 'fake-test-only', 'model': 'text-embedding-3-small'}}
                    body = json.dumps(settings).encode(); info.size = len(body); replaced = True
                destination.addfile(info, io.BytesIO(body) if body is not None else None)
        self.assertTrue(replaced, 'view fixture must have a canonical settings file')
        wire = output.getvalue(); note = json.loads(note_wire)
        note['snapshot_sha256'] = hashlib.sha256(wire).hexdigest()
        self.assertEqual(self.remote(snapshot['key'], 'PUT', wire)[0], 200)
        self.assertEqual(self.remote(snapshot['key']+'.json', 'PUT', json.dumps(note).encode())[0], 200)
        view = self.root/'data/isolated-view/settings.json'; before = view.read_bytes()
        shutil.rmtree(self.root/'data/docs')
        resumed = self.engine(promote=False)
        self.isolation_held(resumed, view=True)
        self.assertFalse((self.root/'data/docs').exists())
        code, raw, headers = request(resumed.base+'/1/indexes/docs/settings')
        self.assertEqual(code, 503, raw)
        self.assertIn('retry-after', {key.lower(): value for key, value in headers.items()})
        self.assertFalse((self.root/'data/docs').exists(), 'a held settings read must not create its missing copy')
        self.assertEqual(view.read_bytes(), before, 'unresolved ownership must not rewrite the surviving sidecar')

    def test_startup_isolation_unrelated_corrupt_settings_do_not_block_registration(self):
        writer = self.isolation_pair()
        (self.root/'data/docs/settings.json').write_text('{')
        code, raw, _ = self.register(writer, self.registration_body('unrelated', self.identities['docs']+'-unrelated'))
        self.assertEqual(code, 202, raw)
        self.wait_registered(writer, 'unrelated')
        ensure_writer(writer, 'unrelated')
        code, raw, _ = self.batch(writer, [{'objectID': 'new', 'marker': 'registered'}], tenant='unrelated')
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'], 'unrelated')
        self.isolation_healthy(writer)
        self.assertEqual(api(writer.base, '/1/indexes/unrelated/new')['marker'], 'registered')
        code, raw, _ = self.register(writer, self.registration_body('docs', self.identities['docs']+'-must-not-steal'))
        self.assertNotIn(code, (200, 202), raw)

    def test_startup_isolation_held_corrupt_settings_reads_are_retryable(self):
        writer = self.isolation_pair()
        writer.process.kill(); writer.process.wait()
        (self.root/'data/docs/settings.json').write_text('{')
        resumed = self.engine(promote=False)
        self.isolation_held(resumed)
        search_key = next(key['value'] for key in api(resumed.base, '/1/keys')['keys']
                          if 'search' in key['acl'] and 'editSettings' not in key['acl'])
        self.isolation_reads_refuse(resumed, search_key)

    def test_startup_isolation_provider_settings_intake_creates_no_row(self):
        writer = self.isolation_pair()
        before = self.status(writer)['source_seq']
        code, raw, _ = request(writer.base+'/1/indexes/docs/settings', 'PUT', {
            'embedders': {'bad': {'source': 'openAi', 'apiKey': 'fake-test-only', 'model': 'text-embedding-3-small'}}})
        self.assertEqual(code, 409, raw)
        self.assertEqual(self.status(writer)['source_seq'], before)
        self.isolation_healthy(writer)

    def test_startup_isolation_corrupt_provider_metadata_tail_holds_only_its_index(self):
        writer = self.isolation_pair()
        task = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage': 11})
        self.wait_settings_published(writer, task['taskID'])
        writer.process.kill(); writer.process.wait()
        changed = False
        for obj in self.logs():
            for row in obj['entries']:
                if row['op_type'] == 'settings':
                    row['payload']['embedders'] = {'bad': {'source': 'openAi', 'apiKey': 'fake-test-only', 'model': 'text-embedding-3-small'}}
                    key = f"log/{self.identities['docs']}/{obj['slot']:020}"
                    obj['digest'] = hashlib.sha256(json.dumps(obj['entries'], separators=(',', ':')).encode()).hexdigest()
                    self.assertEqual(self.remote(key, 'PUT', json.dumps(obj, separators=(',', ':')).encode())[0], 200)
                    changed = True
        self.assertTrue(changed, 'fixture must corrupt an actual logged settings row')
        shutil.rmtree(self.root/'data/docs')
        resumed = self.engine(promote=False)
        self.isolation_held(resumed)
        self.assertIn('userProvided', self.status(resumed)['held'])
        self.assertFalse((self.root/'data/docs').exists(), 'invalid remote rows must not install a live tree')

    def test_startup_isolation_pending_promotion_shared_read_error_still_refuses_start(self):
        writer = self.isolation_pair()
        writer.process.kill(); writer.process.wait()
        file = self.root/'data/docs/ha-log-state.json'
        journal = json.loads(file.read_text())
        self.assertIsNone(journal.get('pending'))
        self.assertIsNone(journal.get('promotion_plan'))
        # Reachable crash boundary: a higher promotion intent is synced before
        # the existing confirmed prefix is scanned into a promotion plan.
        journal['promotion_intent'] = journal['leadership']['promotion_number']+1
        file.write_text(json.dumps(journal))
        next_slot = journal['cursor']['slot']+1
        proxy = self.proxy(); attempts = []
        def before_get(path):
            proxy.read_error = path.endswith(f'/log/{self.identities["docs"]}/{next_slot:020}')
            if proxy.read_error:
                attempts.append(path)
        proxy.before_log_get = before_get
        with self.assertRaises(RuntimeError):
            self.engine(proxy=proxy, promote=False)
        self.assertTrue(attempts, 'shared failure must reach pending promotion, after cursor validation')
        proxy.before_log_get = None; proxy.read_error = False
        resumed = self.engine(proxy=proxy, promote=False)
        self.isolation_healthy(resumed)
        self.assertEqual(api(resumed.base, '/1/indexes/docs/kept')['marker'], 'docs')

    def test_startup_isolation_global_registration_store_error_still_refuses_start(self):
        writer = self.isolation_pair()
        writer.process.kill(); writer.process.wait()
        (self.root/'data/.ha-indexes.json').write_text('{')
        with self.assertRaises(RuntimeError):
            self.engine(promote=False)

    def test_startup_isolation_shared_missing_credentials_still_refuse_start(self):
        # The pinned aws-creds chain probes IMDS only on detected EC2 hosts,
        # and does not implement AWS_EC2_METADATA_DISABLED. Never let this local
        # negative control perform a metadata-service request on such a host.
        for file, prefix in [('/sys/hypervisor/uuid', 'ec2'), ('/sys/class/dmi/id/board_vendor', 'Amazon EC2')]:
            from pathlib import Path
            try:
                ec2 = Path(file).read_text().startswith(prefix)
            except OSError:
                ec2 = False
            if ec2:
                self.skipTest('missing-credential negative control must not request EC2 metadata')
        empty = self.root/'empty-credentials'; empty.write_text('')
        for suffix, identities in [('registered', self.identities), ('empty', {})]:
            with self.subTest(registry=suffix), self.assertRaises(RuntimeError):
                self.engine('missing-credentials-'+suffix, promote=False, extra_env={
                    'FLAPJACK_HA_INDEX_IDENTITIES': json.dumps(identities),
                    'AWS_ACCESS_KEY_ID': None, 'AWS_SECRET_ACCESS_KEY': None, 'AWS_SESSION_TOKEN': None,
                    'AWS_SHARED_CREDENTIALS_FILE': str(empty), 'AWS_CONFIG_FILE': str(empty),
                    'AWS_EC2_METADATA_DISABLED': 'true', 'AWS_PROFILE': None,
                    'AWS_WEB_IDENTITY_TOKEN_FILE': None, 'AWS_ROLE_ARN': None,
                    'AWS_CONTAINER_CREDENTIALS_FULL_URI': None, 'AWS_CONTAINER_CREDENTIALS_RELATIVE_URI': None})

    def test_startup_isolation_live_provider_metadata_error_holds_and_releases_its_gate(self):
        writer = self.isolation_pair()
        proxy = self.proxy()
        identities = {'docs': self.identities['docs'], 'second': self.identities['second']+'-local'}
        follower = self.engine('live-follower', proxy=proxy, promote=False,
                               extra_env={'FLAPJACK_HA_INDEX_IDENTITIES': json.dumps(identities)})
        ensure_writer(follower, 'second')
        code, raw, _ = self.batch(follower, [{'objectID': 'kept', 'marker': 'second'}], tenant='second')
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(follower, json.loads(raw)['taskID'], 'second')
        before = self.status(follower)
        next_slot = before['last_applied_slot']+1
        reached = threading.Event(); release = threading.Event()
        def before_get(path):
            if path.endswith(f"/log/{self.identities['docs']}/{next_slot:020}") and not release.is_set():
                reached.set(); release.wait(10)
        proxy.before_log_get = before_get
        try:
            self.assertTrue(reached.wait(10), 'follower must pause before fetching the new slot')
            task = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage': 12})
            self.wait_settings_published(writer, task['taskID'])
            obj = next(obj for obj in self.logs() if obj['slot'] == next_slot)
            row = next(row for row in obj['entries'] if row['op_type'] == 'settings')
            row['payload']['embedders'] = {'bad': {'source': 'openAi', 'apiKey': 'fake-test-only', 'model': 'text-embedding-3-small'}}
            key = f"log/{self.identities['docs']}/{next_slot:020}"
            obj['digest'] = hashlib.sha256(json.dumps(obj['entries'], separators=(',', ':')).encode()).hexdigest()
            self.assertEqual(self.remote(key, 'PUT', json.dumps(obj, separators=(',', ':')).encode())[0], 200)
            writer.process.kill(); writer.process.wait()
        finally:
            release.set()
        deadline = time.monotonic()+10
        while self.status(follower)['state'] != 'needs_rebuild':
            self.assertLess(time.monotonic(), deadline, 'invalid source-numbered metadata was retried without a hold')
            time.sleep(.01)
        self.assertIn('userProvided', self.status(follower)['held'])
        self.assertEqual(self.status(follower)['source_seq'], before['source_seq'])
        self.assertEqual(self.status(follower)['last_applied_slot'], before['last_applied_slot'])
        self.isolation_held(follower)
        deadline = time.monotonic()+10
        while True:
            code, raw, _ = self.remove_registration(follower)
            if code in (200, 404):
                break
            self.assertEqual(code, 503, raw)
            self.assertLess(time.monotonic(), deadline, 'held replay could not drain for local removal')
            time.sleep(.01)
        self.assertFalse((self.root/'live-follower/docs').exists())
        self.isolation_healthy(follower)

    def test_startup_isolation_held_files_are_byte_identical_after_start(self):
        writer = self.isolation_pair()
        writer.process.kill(); writer.process.wait()
        folder = self.root/'data/docs'
        (folder/'settings.json').write_text('{')
        segment = sorted((folder/'oplog').glob('segment_*.jsonl'))[-1]
        with segment.open('ab') as file:
            file.write(b'{"seq":')
        before = {str(path.relative_to(folder)): path.read_bytes() for path in folder.rglob('*') if path.is_file()}
        resumed = self.engine(promote=False)
        self.assertEqual(self.status(resumed)['state'], 'needs_rebuild')
        after = {str(path.relative_to(folder)): path.read_bytes() for path in folder.rglob('*') if path.is_file()}
        self.assertEqual(set(after), set(before), 'startup changed the held file set')
        for name in before:
            self.assertTrue(after[name] == before[name], 'startup changed held file '+name)
        self.isolation_healthy(resumed)

    def test_startup_isolation_retired_task_floor_failure_is_visible(self):
        writer = self.isolation_pair()
        writer.process.kill(); writer.process.wait()
        registry = self.root/'data/.ha-indexes.json'
        value = json.loads(registry.read_text())
        value.setdefault('retired_identities', []).append(['docs', self.identities['docs']])
        registry.write_text(json.dumps(value))
        file = self.root/'data/docs/ha-log-state.json'
        journal = json.loads(file.read_text()); journal['max_task_number'] = 9223372036854775807
        file.write_text(json.dumps(journal))
        resumed = self.engine(promote=False)
        state = self.status(resumed)
        self.assertTrue(state['held'], state)
        self.assertFalse(state['writable'], state)
        self.isolation_healthy(resumed)

    def test_startup_isolation_real_view_name_clash_still_refuses(self):
        writer = self.isolation_pair(views=True)
        writer.process.kill(); writer.process.wait()
        (self.root/'data/second/settings.json').write_text('{')
        writer = self.engine(promote=False)
        self.assertEqual(self.registered_status(writer, 'second')['state'], 'needs_rebuild')
        file = self.root/'data/isolated-view/settings.json'; before = file.read_bytes()
        code, raw, _ = self.register(writer, self.registration_body('isolated-view', 'must-not-steal-view'))
        self.assertEqual(code, 409, raw)
        self.assertEqual(file.read_bytes(), before)
        self.assertEqual(api(writer.base, '/1/indexes/docs/kept')['marker'], 'docs')

    def test_startup_isolation_retire_never_loaded_held_copy_completes(self):
        writer = self.isolation_pair()
        writer.process.kill(); writer.process.wait()
        (self.root/'data/docs/settings.json').write_text('{')
        resumed = self.engine(promote=False)
        self.assertEqual(self.status(resumed)['state'], 'needs_rebuild')
        code, raw, _ = request(resumed.base+'/internal/ha/indexes', 'DELETE', {
            'tenant_id': 'docs', 'identity': self.identities['docs'], 'retire': True}, timeout=10)
        self.assertEqual(code, 200, raw)
        self.assertEqual(request(resumed.base+'/internal/ha/status?tenant_id=docs')[0], 404)
        self.assertFalse((self.root/'data/docs').exists())
        self.assertTrue(any(entry['payload'].get('objectID') == 'kept' for obj in self.logs() for entry in obj['entries']))
        self.isolation_healthy(resumed)

    def test_startup_isolation_inventory_keeps_held_in_complete_registry(self):
        writer = self.isolation_pair()
        writer.process.kill(); writer.process.wait()
        (self.root/'data/docs/settings.json').write_text('{')
        resumed = self.engine(promote=False)
        code, raw, _ = request(resumed.base+'/internal/storage')
        self.assertEqual(code, 200, raw)
        physical = {item['id']: item['doc_count'] for item in json.loads(raw)['tenants']}
        self.assertEqual(physical, {'second': 1})
        census = api(resumed.base, '/internal/ha/indexes')['indexes']
        self.assertEqual({row['tenant_id'] for row in census}, {'docs', 'second'})
        self.assertEqual(next(row for row in census if row['tenant_id'] == 'docs')['state'], 'needs_rebuild')
        self.assertNotIn('docs', {row['name'] for row in api(resumed.base, '/1/indexes')['items']})
        self.isolation_healthy(resumed)

    def isolation_graceful_shutdown_drains_healthy_queue(self, pipeline):
        writer = self.isolation_pair()
        writer.process.kill(); writer.process.wait()
        (self.root/'data/second/settings.json').write_text('{')
        gate = self.root/'healthy-shutdown-write'
        resumed = self.engine(promote=False, extra_env={
            'FLAPJACK_HA_PIPELINE': pipeline, 'FLAPJACK_HA_ACK_TIMEOUT_MS': '500',
            'FLAPJACK_HA_TEST_DOCUMENT_GATE': str(gate),
            'RUST_LOG': 'warn,flapjack_http::server=info'})
        try:
            code, raw, _ = self.batch(resumed, [{'objectID': 'queued-at-shutdown', 'marker': 'drained'}])
            self.assertEqual(code, 503, raw)
            self.assertTrue(gate.with_suffix('.reached').exists(), 'healthy write must be queued at shutdown')
            code, raw, _ = request(resumed.base+'/internal/release-write-fence/acquire', 'POST',
                                   {'transactionId': 'startup-isolation-drain'}, timeout=5)
            self.assertEqual(code, 200, raw)
            resumed.process.terminate()
            deadline = time.monotonic()+10
            from pathlib import Path
            while 'cleaning up...' not in Path(resumed.log.name).read_text():
                self.assertIsNone(resumed.process.poll(), Path(resumed.log.name).read_text())
                self.assertLess(time.monotonic(), deadline, 'graceful shutdown never reached queue drain')
                time.sleep(.01)
            gate.with_suffix('.release').write_text('continue')
            self.assertEqual(resumed.process.wait(timeout=15), 0, Path(resumed.log.name).read_text())
            receipt = json.loads((self.root/'shutdown-inventory.json').read_text())
            self.assertEqual(receipt['transactionId'], 'startup-isolation-drain')
            self.assertEqual(receipt['inventory'], [{'indexId': 'docs', 'documentCount': 2}])
            restarted = self.engine(promote=False)
            self.assertEqual(api(restarted.base, '/1/indexes/docs/queued-at-shutdown')['marker'], 'drained')
            code, raw, _ = request(restarted.base+'/1/indexes/docs/kept')
            if code == 404 or code == 200 and json.loads(raw).get('marker') != 'docs':
                self.stop_for_safety('accepted write lost', {'tenant': 'docs', 'objectID': 'kept'})
            self.assertEqual(code, 200, raw)
        finally:
            gate.with_suffix('.release').write_text('continue')

    def test_startup_isolation_graceful_shutdown_drains_healthy_queue_and_writes_receipt(self):
        self.isolation_graceful_shutdown_drains_healthy_queue('1')

    def test_startup_isolation_graceful_shutdown_without_pipeline_drains_healthy_queue(self):
        self.isolation_graceful_shutdown_drains_healthy_queue('0')

    def test_startup_isolation_release_fence_stays_an_authenticated_engine_control(self):
        writer = self.isolation_pair()
        path = writer.base+'/internal/release-write-fence/'
        body = {'transactionId': 'startup-isolation-control'}
        code, raw, _ = request(path+'acquire', 'POST', body)
        self.assertEqual(code, 200, raw)
        self.assertTrue(api(writer.base, '/internal/release-write-fence/status')['active'])
        self.assertEqual(self.batch(writer, [{'objectID': 'must-fence'}], tenant='second')[0], 503)
        code, raw, _ = request(path+'release', 'POST', body, headers={'X-Algolia-API-Key': 'invalid-test-key'})
        self.assertEqual(code, 403, raw)
        code, raw, _ = request(path+'release', 'POST', body)
        self.assertEqual(code, 200, raw)
        self.isolation_healthy(writer)

    def isolation_reads_refuse(self, engine, search_key):
        routes = [('POST', 'query', {'query': ''}), ('GET', 'kept', None),
                  ('POST', 'browse', {}), ('GET', 'settings', None),
                  ('GET', 'rules/missing', None), ('POST', 'rules/search', {}),
                  ('GET', 'synonyms/missing', None), ('POST', 'synonyms/search', {}),
                  ('POST', '/1/indexes/*/objects', {'requests': [
                      {'indexName': 'second', 'objectID': 'kept'}, {'indexName': 'docs', 'objectID': 'kept'}]}),
                  ('POST', 'facets/marker/query', {'facetQuery': 'd'}),
                  ('POST', 'facets/marker/searchForFacetValues', {'facetQuery': 'd'}),
                  ('POST', '/1/indexes/*/queries', {'requests': [{'indexName': 'docs', 'params': 'query='}]}),
                  ('POST', '/1/indexes/*/queries', {'requests': [
                      {'indexName': 'docs', 'type': 'facet', 'facet': 'marker', 'facetQuery': 'd'}]}),
                  ('POST', '/1/indexes/*/recommendations', {'requests': [
                      {'indexName': 'docs', 'model': 'looking-similar', 'objectID': 'kept', 'threshold': 0}]}),
                  ('POST', 'chat', {'query': 'kept'})]
        for method, suffix, body in routes:
            with self.subTest(read=suffix, body=body):
                search = suffix in ('query', '/1/indexes/*/queries')
                headers = {'X-Algolia-API-Key': search_key} if search else None
                path = suffix if suffix.startswith('/') else '/1/indexes/docs/'+suffix
                code, raw, response_headers = request(engine.base+path, method, body, headers)
                if search:
                    self.assertNotIn(b'private-marker', raw, 'a search-only key received an unretrievable attribute')
                self.assertEqual(code, 503, raw)
                self.assertIn('retry-after', {key.lower(): value for key, value in response_headers.items()})

    def isolation_loaded_hold(self, cause):
        # Setup and healthy-index writes need the product's normal deadline.
        # The uploader's broken journal must cause a hold and 503; a short
        # engine-wide timeout is neither the fault nor proof of that refusal.
        writer = self.isolation_pair()
        task = self.metadata_call(writer, 'PUT', 'settings', {'unretrievableAttributes': ['secret']})
        self.wait_settings_published(writer, task['taskID'])
        code, raw, _ = self.batch(writer, [{'objectID': 'kept', 'marker': 'docs', 'secret': 'private-marker'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        search_key = next(key['value'] for key in api(writer.base, '/1/keys')['keys']
                          if 'search' in key['acl'] and 'editSettings' not in key['acl'])
        code, raw, _ = request(writer.base+'/1/indexes/docs/query', 'POST', {'query': ''},
                               {'X-Algolia-API-Key': search_key})
        self.assertEqual(code, 200, raw)
        self.assertNotIn(b'private-marker', raw)
        self.assertEqual(api(writer.base, '/1/indexes/docs/kept')['secret'], 'private-marker')
        folder = self.root/'data/docs'
        if cause == 'startup-catchup':
            writer.process.kill(); writer.process.wait()
            state = folder/'ha-log-state.json'; journal = json.loads(state.read_text())
            journal['role'] = 'follower'; state.write_text(json.dumps(journal))
            key = f"log/{self.identities['docs']}/{journal['cursor']['slot']+1:020}"
            self.assertEqual(self.remote(key, 'PUT', b'not-json', {'If-None-Match': '*'})[0], 200)
            writer = self.engine(promote=False)
        elif cause == 'uploader':
            state = folder/'ha-log-state.json'; state.rename(folder/'retained-journal')
            state.mkdir()
            started = time.monotonic()
            code, raw, _ = self.batch(writer, [{'objectID': 'unconfirmed'}])
            self.measurements['isolation_uploader_refusal_ms'] = (time.monotonic()-started)*1000
            self.assertEqual(code, 503, raw)
        elif cause == 'disappeared-folder':
            folder.rename(self.root/'retained-docs')
        elif cause == 'fencing':
            journal = json.loads((folder/'ha-log-state.json').read_text())
            key = f"log/{self.identities['docs']}/{journal['cursor']['slot']+1:020}"
            self.assertEqual(self.remote(key, 'PUT', b'not-json', {'If-None-Match': '*'})[0], 200)
        else:
            self.fail(cause)
        deadline = time.monotonic()+10
        while self.status(writer)['state'] != 'needs_rebuild':
            self.assertLess(time.monotonic(), deadline, 'fixture did not reach its hold site: '+cause)
            time.sleep(.01)
        self.isolation_reads_refuse(writer, search_key)
        self.isolation_healthy(writer)

    def test_startup_isolation_healthy_commit_uses_the_product_deadline(self):
        from unittest.mock import patch
        original = self.engine
        def slow_engine(**options):
            env = dict(options.pop('extra_env', {}))
            env['FLAPJACK_WRITE_QUEUE_TEST_COMMIT_DELAY_MS'] = '750'
            return original(extra_env=env, **options)
        with patch.object(self, 'engine', side_effect=slow_engine):
            self.isolation_loaded_hold('fencing')

    def test_startup_isolation_loaded_reads_refuse_after_catchup_hold(self):
        self.isolation_loaded_hold('startup-catchup')

    def test_startup_isolation_loaded_reads_refuse_after_uploader_hold(self):
        self.isolation_loaded_hold('uploader')

    def test_startup_isolation_loaded_reads_refuse_after_folder_hold(self):
        self.isolation_loaded_hold('disappeared-folder')

    def test_startup_isolation_loaded_reads_refuse_after_fencing_hold(self):
        self.isolation_loaded_hold('fencing')

    def test_startup_isolation_ready_and_metrics_ignore_held_copy(self):
        resumed = self.isolation_restart_with_damage('journal')
        code, raw, _ = request(resumed.base+'/health/ready')
        self.assertEqual(code, 200, raw)
        self.assertTrue(json.loads(raw)['ready'])
        self.assertEqual(json.loads(raw)['heldIndexes'], 1)
        self.assertEqual(request(resumed.base+'/metrics')[0], 200)
        self.isolation_healthy(resumed)

    def isolation_retire_damaged_copy(self, cause):
        resumed = self.isolation_restart_with_damage(cause)
        code, raw, _ = self.retire_crash_copy(resumed)
        self.assertEqual(code, 200, raw)
        self.assertFalse((self.root/'data/docs').exists())
        self.assertEqual(request(resumed.base+'/internal/ha/status?tenant_id=docs')[0], 404)
        self.assertEqual(self.retire_crash_copy(resumed)[0], 404)
        resumed.process.kill(); resumed.process.wait()
        restarted = self.engine(promote=False)
        self.assertEqual(request(restarted.base+'/internal/ha/status?tenant_id=docs')[0], 404)
        self.assertFalse((self.root/'data/docs').exists())
        self.assertTrue(any(entry['payload'].get('objectID') == 'kept' for obj in self.logs() for entry in obj['entries']))
        self.isolation_healthy(restarted)

    def test_startup_isolation_retire_corrupt_journal_completes(self):
        self.isolation_retire_damaged_copy('journal')

    def test_startup_isolation_retire_oplog_error_completes(self):
        self.isolation_retire_damaged_copy('oplog')

    def test_startup_isolation_retire_suffix_error_completes(self):
        self.isolation_retire_damaged_copy('suffix')

    def test_startup_isolation_retire_vector_cleanup_error_completes(self):
        self.isolation_retire_damaged_copy('vectors')

    def test_startup_isolation_retire_corrupt_view_completes(self):
        self.isolation_retire_damaged_copy('view-json')

    def test_startup_isolation_retire_unreadable_view_completes(self):
        self.isolation_retire_damaged_copy('view-directory')

    def test_startup_isolation_retire_invalid_view_policy_completes(self):
        self.isolation_retire_damaged_copy('view-policy')

    def test_startup_isolation_retire_foreign_journal_refusal_leaves_registry_unchanged(self):
        writer = self.isolation_pair(); writer.process.kill(); writer.process.wait()
        state = self.root/'data/docs/ha-log-state.json'; journal = json.loads(state.read_text())
        journal['identity'] = 'foreign-identity'; state.write_text(json.dumps(journal))
        resumed = self.engine(promote=False)
        self.assertEqual(self.status(resumed)['state'], 'needs_rebuild')
        registry = self.root/'data/.ha-indexes.json'; before = registry.read_bytes()
        code, raw, _ = self.retire_crash_copy(resumed)
        self.assertEqual(code, 503, raw)
        self.assertEqual(registry.read_bytes(), before, 'a refused preflight durably marked the identity retired')
        self.assertTrue(state.parent.exists())
        self.isolation_healthy(resumed)

    def test_startup_isolation_retire_uses_disk_pending_after_readonly_validation_failure(self):
        writer = self.engine(extra_env={'FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC': 'docs',
                                         'FLAPJACK_HA_ACK_TIMEOUT_MS': '350'})
        code, raw, _ = self.batch(writer, [{'objectID': 'pending', 'marker': 'whole'}])
        self.assertEqual(code, 503, raw)
        state = self.root/'data/docs/ha-log-state.json'; deadline = time.monotonic()+5
        while not json.loads(state.read_text()).get('pending_wire'):
            self.assertLess(time.monotonic(), deadline, 'no immutable disk pending wire'); time.sleep(.01)
        writer.process.kill(); writer.process.wait()
        journal = json.loads(state.read_text()); wire = journal['pending_wire'].encode()
        pending = json.loads(wire); key = f"log/{self.identities['docs']}/{pending['slot']:020}"
        self.assertEqual(self.remote(key)[0], 404)
        journal['own_writer_id'] = 'invalid-local-authority'; state.write_text(json.dumps(journal))
        resumed = self.engine(promote=False)
        self.assertEqual(self.status(resumed)['state'], 'needs_rebuild')
        code, raw, _ = self.retire_crash_copy(resumed)
        self.assertEqual(code, 200, raw)
        self.assertEqual(self.remote(key)[:2], (200, wire), 'retire ignored the durable pending batch')
        matches = [obj for obj in self.logs() if obj['batch_id'] == pending['batch_id']]
        self.assertEqual([obj['slot'] for obj in matches], [pending['slot']])
        self.assertFalse(state.parent.exists())

    def test_startup_isolation_retire_invalid_pending_wire_never_resends_it(self):
        writer = self.engine(extra_env={'FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC': 'docs',
                                         'FLAPJACK_HA_ACK_TIMEOUT_MS': '350'})
        code, raw, _ = self.batch(writer, [{'objectID': 'pending-invalid', 'marker': 'whole'}])
        self.assertEqual(code, 503, raw)
        state = self.root/'data/docs/ha-log-state.json'; deadline = time.monotonic()+5
        while not json.loads(state.read_text()).get('pending_wire'):
            self.assertLess(time.monotonic(), deadline, 'no disk pending wire'); time.sleep(.01)
        writer.process.kill(); writer.process.wait()
        journal = json.loads(state.read_text()); pending = json.loads(journal['pending_wire'])
        pending['entries'][0]['payload']['body']['marker'] = 'invalid-digest'
        journal['pending_wire'] = json.dumps(pending, separators=(',', ':'))
        state.write_text(json.dumps(journal))
        key = f"log/{self.identities['docs']}/{pending['slot']:020}"
        self.assertEqual(self.remote(key)[0], 404)
        resumed = self.engine(promote=False)
        self.assertEqual(self.status(resumed)['state'], 'needs_rebuild')
        code, raw, _ = self.retire_crash_copy(resumed)
        self.assertEqual(code, 200, raw)
        self.assertEqual(self.remote(key)[0], 404, 'retirement uploaded invalid pending bytes')
        self.assertFalse(state.parent.exists())
        self.assertEqual(self.retire_crash_copy(resumed)[0], 404)

    def test_startup_isolation_chat_hold_after_settings_is_retryable(self):
        import concurrent.futures
        gate = self.root/'chat-settings-gate'
        writer = self.isolation_pair(extra_env={'FLAPJACK_AI_BASE_URL': 'stub',
            'FLAPJACK_AI_API_KEY': 'local-chat-stub', 'TOKIO_WORKER_THREADS': '4',
            'FLAPJACK_HA_TEST_CHAT_SETTINGS_GATE': str(gate)})
        task = self.metadata_call(writer, 'PUT', 'settings', {'mode': 'neuralSearch'})
        self.wait_settings_published(writer, task['taskID'])
        self.assertEqual(request(writer.base+'/1/indexes/docs/chat', 'POST', {'query': 'kept'})[0], 200)
        gate.with_suffix('.armed').touch()
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            chat = pool.submit(request, writer.base+'/1/indexes/docs/chat', 'POST', {'query': 'kept'}, None, 15)
            try:
                deadline = time.monotonic()+5
                while not gate.with_suffix('.reached').exists():
                    self.assertFalse(chat.done(), 'chat did not reach its post-settings checkpoint')
                    self.assertLess(time.monotonic(), deadline, 'chat never reached its post-settings checkpoint')
                    time.sleep(.01)
                # Only this request is parked, after the initial health/settings
                # read and before retrieval checks health again. Other consumers
                # retain a regular settings file and cannot block on our barrier.
                self.assertFalse(chat.done(), 'post-settings checkpoint did not park chat')
                (self.root/'data/docs').rename(self.root/'retained-chat-docs')
                deadline = time.monotonic()+5
                while self.status(writer)['state'] != 'needs_rebuild':
                    self.assertLess(time.monotonic(), deadline, 'folder loss never held the loaded chat index')
                    time.sleep(.01)
            finally:
                gate.with_suffix('.release').touch()
            code, raw, headers = chat.result(timeout=15)
            self.assertEqual(code, 503, raw)
            self.assertIn('retry-after', {key.lower(): value for key, value in headers.items()})
        self.isolation_healthy(writer)
