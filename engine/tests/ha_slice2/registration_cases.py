"""Private HA membership changes on a running engine."""
import json
import shutil
import hashlib
import time
import threading
import concurrent.futures
from urllib.parse import urlencode
from xml.etree import ElementTree as ET
from step1_probe import api, request


class RegistrationCases:
    def test_registry_status_list_covers_every_registered_copy(self):
        engine = self.engine(promote=False)
        body = self.registration_body('other', self.identities['docs']+'-other')
        self.assertEqual(self.register(engine, body)[0], 202)
        self.wait_registered(engine, 'other')
        code, raw, _ = request(engine.base+'/internal/ha/indexes')
        self.assertEqual(code, 200, raw)
        rows = json.loads(raw)['indexes']
        self.assertEqual([row['tenant_id'] for row in rows], sorted([*self.identities, 'other']))
        for row in rows:
            expected = self.registered_status(engine, row['tenant_id'])
            self.assertEqual(set(row)-{'tenant_id'}, set(expected))
            for key, value in expected.items():
                if key not in ('last_applied_age_ms', 's3'):
                    self.assertEqual(row[key], value, (row['tenant_id'], key))
        # Removing an idle follower must remove it from the census as well.
        code, raw, _ = request(engine.base+'/internal/ha/indexes', 'DELETE',
                               {'tenant_id': 'other', 'identity': body['identity']})
        self.assertEqual(code, 200, raw)
        code, raw, _ = request(engine.base+'/internal/ha/indexes')
        self.assertEqual(code, 200, raw)
        self.assertEqual([row['tenant_id'] for row in json.loads(raw)['indexes']], sorted(self.identities))

    def test_registry_status_list_requires_admin_and_is_off_by_default(self):
        bootstrap = self.engine(enabled=False)
        key = api(bootstrap.base, '/1/keys', 'POST', {'acl': ['search'], 'indexes': ['*']})['key']
        bootstrap.close()
        engine = self.engine(promote=False)
        code, raw, _ = request(engine.base+'/internal/ha/indexes', headers={'X-Algolia-API-Key': key})
        self.assertEqual(code, 403, raw)
        off = self.engine('off', enabled=False)
        code, raw, _ = request(off.base+'/internal/ha/indexes')
        self.assertEqual(code, 404, raw)
        self.assertFalse((self.root/'off'/'.ha-indexes.json').exists())

    def registration_body(self, tenant='docs', identity=None, snapshots=False):
        return {'tenant_id': tenant, 'identity': identity or self.identities[tenant],
                'bucket': self.bucket, 'region': self.store.region,
                'prefix': self.prefix, 'snapshots': snapshots}

    def register(self, engine, body):
        return request(engine.base + '/internal/ha/indexes', 'POST', body)

    def remove_registration(self, engine, tenant='docs', identity=None):
        return request(engine.base + '/internal/ha/indexes', 'DELETE', {
            'tenant_id': tenant, 'identity': identity or self.identities[tenant]})

    def registered_status(self, engine, tenant='docs'):
        return api(engine.base, '/internal/ha/status?tenant_id=' + tenant)

    def wait_registered(self, engine, tenant='docs', timeout=20):
        deadline = time.monotonic() + timeout
        while True:
            state = self.registered_status(engine, tenant)
            if state['state'] == 'following' and state['end_confirmed_at_ms'] is not None:
                return state
            self.assertNotEqual(state['state'], 'needs_rebuild', state)
            self.assertLess(time.monotonic(), deadline, 'runtime registration did not finish')
            time.sleep(.02)

    def test_register_index_on_running_engine_without_restart(self):
        engine = self.engine()
        body = self.registration_body('other', self.identities['docs'] + '-other')
        code, raw, _ = self.register(engine, body)
        self.assertEqual(code, 202, raw)
        state = self.wait_registered(engine, 'other')
        self.assertEqual(state['identity'], body['identity'])
        self.assertFalse(state['snapshots'])
        self.assertEqual(state['last_applied_slot'], 0)
        self.assertIsNone(state['takeover_slot'])
        self.assertEqual(self.batch(engine, [{'objectID': 'refused'}], 'other')[0], 503)

    def test_empty_identity_configuration_starts_and_registration_survives_restart(self):
        env = {'FLAPJACK_HA_INDEX_IDENTITIES': None}
        engine = self.engine(promote=False, extra_env=env)
        body = self.registration_body()
        self.assertEqual(self.register(engine, body)[0], 202)
        self.wait_registered(engine)
        engine.process.kill(); engine.process.wait()
        engine = self.engine(promote=False, extra_env=env)
        state = self.wait_registered(engine)
        self.assertEqual(state['identity'], body['identity'])
        self.assertEqual(self.register(engine, body)[0], 202)

    def test_unknown_ha_status_is_not_found_and_creates_nothing(self):
        engine = self.engine()
        code, raw, _ = request(engine.base + '/internal/ha/status?tenant_id=unknown')
        self.assertEqual(code, 404, raw)
        self.assertFalse((self.root / 'data' / 'unknown').exists())

    def test_takeover_slot_stays_at_own_claim_through_writes_and_restart(self):
        engine = self.engine()
        self.assertEqual(self.status(engine)['takeover_slot'], 1)
        code,raw,_=self.batch(engine, [{'objectID': 'one', 'marker': 'kept'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(engine,json.loads(raw)['taskID'])
        self.assertGreater(self.status(engine)['last_applied_slot'], 1)
        self.assertEqual(self.status(engine)['takeover_slot'], 1)
        engine.process.kill(); engine.process.wait()
        resumed = self.engine(promote=False)
        self.assertEqual(self.status(resumed)['takeover_slot'], 1)
        self.assert_acknowledged_documents(resumed, {'one': {'marker': 'kept'}})

    def test_registration_idempotent_snapshots_mutable_and_other_fields_immutable(self):
        engine = self.engine(promote=False)
        body = self.registration_body()
        self.assertEqual(self.register(engine, body)[0], 202)
        self.assertEqual(self.register(engine, {**body, 'snapshots': True})[0], 202)
        self.assertTrue(self.status(engine)['snapshots'])
        for key in ('identity', 'bucket', 'region', 'prefix'):
            changed = {**body, key: body[key] + '-different'}
            self.assertEqual(self.register(engine, changed)[0], 409, changed)
        self.assertEqual(self.register(engine, {**body, 'tenant_id': 'alias'})[0], 409)
        engine.close()
        resumed = self.engine(promote=False)
        self.assertTrue(self.status(resumed)['snapshots'])

    def test_remove_follower_deletes_local_folder_not_s3_and_suppresses_stale_bootstrap(self):
        writer = self.engine('writer')
        self.assertEqual(self.batch(writer, [{'objectID': 'kept', 'marker': 'accepted'}])[0], 200)
        follower = self.engine(promote=False)
        self.wait_document(follower, 'kept', {'marker': 'accepted'})
        before = self.logs(include_takeovers=True)
        code, raw, _ = self.remove_registration(follower)
        self.assertEqual(code, 200, raw)
        self.assertFalse((self.root/'data'/'docs').exists())
        self.assertEqual(self.logs(include_takeovers=True), before)
        self.assertEqual(request(follower.base+'/internal/ha/status?tenant_id=docs')[0], 404)
        self.assertEqual(self.remove_registration(follower)[0], 404)
        follower.close()
        resumed = self.engine(promote=False)
        self.assertEqual(request(resumed.base+'/internal/ha/status?tenant_id=docs')[0], 404)
        self.assertFalse((self.root/'data'/'docs').exists())
        self.assertEqual(self.register(resumed, self.registration_body())[0], 202)
        self.wait_registered(resumed)
        self.assert_acknowledged_documents(resumed, {'kept': {'marker': 'accepted'}})
        self.measurements['runtime_remove'] = {'s3_objects_before': len(before),
            's3_objects_after': len(self.logs(include_takeovers=True)), 'local_folder_removed': True}

    def test_remove_writer_refuses_only_after_probe_and_wrong_identity_is_conflict(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy, extra_env={'FLAPJACK_HA_POLL_INTERVAL_MS': '600000'})
        before = len(proxy.reads)
        code, raw, _ = self.remove_registration(engine)
        self.assertEqual(code, 409, raw)
        self.assertGreater(len(proxy.reads), before)
        self.assertEqual(self.remove_registration(engine, identity='wrong')[0], 409)
        self.assertTrue((self.root/'data'/'docs').exists())
        self.assertEqual(self.batch(engine, [{'objectID': 'after-refusal'}])[0], 200)

    def test_register_returns_202_while_restore_waits_and_status_is_restoring(self):
        writer = self.engine('source')
        self.assertEqual(self.batch(writer, [{'objectID': 'kept', 'marker': 'snapshot'}])[0], 200)
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        proxy = self.proxy(); proxy.download_release.clear()
        follower = self.engine(proxy=proxy, promote=False,
            extra_env={'FLAPJACK_HA_INDEX_IDENTITIES': None})
        started = time.monotonic()
        try:
            code, raw, _ = self.register(follower, self.registration_body())
            elapsed = time.monotonic() - started
            self.assertEqual(code, 202, raw)
            self.assertLess(elapsed, 1)
            self.assertTrue(proxy.download_reached.wait(10))
            state = self.status(follower)
            self.assertEqual(state['state'], 'restoring')
            self.assertFalse(state['writable'])
            self.assertIsNone(state['end_confirmed_at_ms'])
            self.assertEqual(self.batch(follower, [{'objectID': 'refused'}])[0], 503)
        finally:
            proxy.download_release.set()
        self.wait_registered(follower)
        self.assert_acknowledged_documents(follower, {'kept': {'marker': 'snapshot'}})
        self.measurements['runtime_register'] = {'response_seconds': elapsed,
            'register_to_end_seconds': time.monotonic()-started}

    def test_superseded_writer_rebuild_keeps_other_index_searching_and_writing(self):
        engine = self.engine(extra_env={'FLAPJACK_HA_POLL_INTERVAL_MS': '100'})
        code,raw,_=self.batch(engine, [{'objectID': 'kept', 'marker': 'accepted'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(engine,json.loads(raw)['taskID'])
        code,raw,_=self.batch(engine, [{'objectID': 'healthy', 'marker': 'other'}], 'second')
        self.assertEqual(code,200,raw)
        self.wait_settings_published(engine,json.loads(raw)['taskID'],tenant='second')
        candidate = self.engine('candidate', promote=False)
        self.assertEqual(self.promote(candidate, 2)[0], 200)
        self.assert_acknowledged_documents(candidate, {'kept': {'marker': 'accepted'}})
        failures = []; searches = []; writes = []; stop = threading.Event()
        def traffic():
            while not stop.is_set():
                code, _, _ = request(engine.base+'/1/indexes/second/query', 'POST', {'query': '', 'hitsPerPage': 0})
                searches.append(code)
                if code != 200: failures.append(('search', code))
                code, _, _ = self.batch(engine, [{'objectID': 'healthy', 'marker': 'other'}], 'second')
                writes.append(code)
                if code != 200: failures.append(('write', code))
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            task = pool.submit(traffic)
            try:
                started = time.monotonic()
                code, raw, _ = self.remove_registration(engine)
                self.assertEqual(code, 200, raw)
                self.assertEqual(self.register(engine, self.registration_body())[0], 202)
                self.wait_registered(engine)
                elapsed = time.monotonic()-started
            finally:
                stop.set(); task.result(timeout=30)
        self.assertTrue(searches); self.assertTrue(writes)
        self.assertEqual(failures, [])
        self.assert_acknowledged_documents(engine, {'kept': {'marker': 'accepted'}})
        self.measurements['E-e'] = {'failed_searches': 0,
            'successful_searches': len(searches), 'failed_writes': 0,
            'successful_writes': len(writes), 'seconds_to_follow': elapsed}

    def test_ha_allows_application_configuration_install_before_registration(self):
        engine = self.engine(promote=False)
        snapshot = {'application_id': 'flapjack', 'revision': 0, 'content_sha256': '',
            'settings': {'disableStandardEntries': {}}, 'stopwords': [], 'plurals': [], 'compounds': []}
        snapshot['content_sha256'] = hashlib.sha256(json.dumps(snapshot,
            sort_keys=True, separators=(',', ':')).encode()).hexdigest()
        code, raw, _ = request(engine.base+'/internal/application-configuration', 'PUT', snapshot)
        self.assertEqual(code, 200, raw)
        self.assertEqual(json.loads(raw)['content_sha256'], snapshot['content_sha256'])
        current = api(engine.base, '/internal/application-configuration')
        self.assertEqual(current, snapshot)
        # Dictionary installation does not grant a follower write admission.
        settings_path = self.root/'data/docs/settings.json'
        before = settings_path.read_bytes() if settings_path.exists() else None
        code, raw, _ = request(engine.base+'/1/indexes/docs/settings', 'PUT', {})
        self.assertEqual(code, 503, raw)
        self.assertNotIn('taskID', json.loads(raw))
        self.assertEqual(settings_path.read_bytes() if settings_path.exists() else None, before)
        self.assertEqual(api(engine.base, '/internal/application-configuration'), snapshot)

    def test_registration_routes_require_admin_and_stay_unmounted_with_flag_off(self):
        bootstrap = self.engine(enabled=False)
        key = api(bootstrap.base, '/1/keys', 'POST', {'acl': ['search'], 'indexes': ['*']})['key']
        bootstrap.close()
        engine = self.engine(promote=False)
        headers = {'X-Algolia-API-Key': key}
        for method in ('POST', 'DELETE'):
            body = self.registration_body() if method == 'POST' else {
                'tenant_id': 'docs', 'identity': self.identities['docs']}
            code, raw, _ = request(engine.base+'/internal/ha/indexes', method, body, headers)
            self.assertEqual(code, 403, raw)
        off = self.engine('off', enabled=False)
        self.assertEqual(self.register(off, self.registration_body())[0], 404)
        self.assertEqual(self.remove_registration(off)[0], 404)
        self.assertFalse((self.root/'off'/'.ha-indexes.json').exists())

    def registration_object_keys(self):
        keys = []; continuation = None
        while True:
            query = {'list-type': '2', 'prefix': self.prefix + '/'}
            if continuation: query['continuation-token'] = continuation
            code, raw, _ = self.store.request('/' + self.bucket + '/?' + urlencode(query))
            self.assertEqual(code, 200, raw)
            root = ET.fromstring(raw)
            keys.extend(node.text for node in root.findall('.//{*}Contents/{*}Key'))
            if root.findtext('{*}IsTruncated') != 'true': return sorted(keys)
            continuation = root.findtext('{*}NextContinuationToken')
            self.assertTrue(continuation)

    def test_runtime_registration_lifecycle_measurement(self):
        writer = self.engine('writer')
        expected = {'snapshot': {'marker': 'base'}, 'tail': {'marker': 'log'}}
        code,raw,_=self.batch(writer, [{'objectID': 'snapshot', **expected['snapshot']}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        code,raw,_=self.batch(writer, [{'objectID': 'tail', **expected['tail']}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        env = {'FLAPJACK_HA_INDEX_IDENTITIES': None}
        follower = self.engine(promote=False, extra_env=env)
        started = time.monotonic()
        self.assertEqual(self.register(follower, self.registration_body())[0], 202)
        state = self.wait_registered(follower)
        elapsed = time.monotonic()-started
        self.assert_acknowledged_documents(follower, expected)
        follower.close()
        follower = self.engine(promote=False, extra_env=env)
        resumed = self.wait_registered(follower)
        self.assertEqual(resumed['identity'], self.identities['docs'])
        self.assertEqual(resumed['last_applied_slot'], state['last_applied_slot'])
        before = self.registration_object_keys()
        code, raw, _ = self.remove_registration(follower)
        self.assertEqual(code, 200, raw)
        self.assertFalse((self.root/'data'/'docs').exists())
        after = self.registration_object_keys()
        self.assertEqual(before, after)
        self.assertEqual(self.remove_registration(writer)[0], 409)
        self.assert_acknowledged_documents(writer, expected)
        self.measurements['E-d'] = {'register_to_end_seconds': elapsed,
            'applied_slot': state['last_applied_slot'], 'registered_after_restart': True,
            's3_objects_before_remove': len(before), 's3_objects_after_remove': len(after),
            'local_folder_removed': True, 'writer_remove_status': 409, 'missing_accepted': 0}

    def test_runtime_membership_respects_persisted_global_mutation_fence(self):
        bootstrap = self.engine(enabled=False)
        api(bootstrap.base, '/internal/release-write-fence/acquire', 'POST',
            {'transactionId': 'ha-runtime-registration-fence'})
        bootstrap.close()
        engine = self.engine(promote=False)
        other = self.registration_body('other', self.identities['docs']+'-other')
        self.assertEqual(self.register(engine, other)[0], 503)
        self.assertFalse((self.root/'data'/'other').exists())
        self.assertEqual(self.remove_registration(engine)[0], 503)
        self.assertTrue((self.root/'data'/'docs').exists())
        self.assertEqual(self.status(engine)['state'], 'following')

    def test_registration_routes_are_unmounted_without_authentication(self):
        from step1_probe import Engine
        env = {**self.store.env(), 'FLAPJACK_HA_S3_LOG': '1',
            'FLAPJACK_S3_BUCKET': self.bucket, 'FLAPJACK_S3_REGION': self.store.region,
            'FLAPJACK_HA_S3_PREFIX': self.prefix, 'FLAPJACK_SNAPSHOT_INTERVAL': '0',
            'FLAPJACK_HA_INDEX_IDENTITIES': None, 'FLAPJACK_ENV': 'development'}
        engine = Engine(self.binary, self.root/'no-auth', env, auth=False)
        self.engines.append(engine); self.live_engines.append(engine)
        for method, body in [('POST', self.registration_body()),
            ('DELETE', {'tenant_id': 'docs', 'identity': self.identities['docs']})]:
            code, raw, _ = request(engine.base+'/internal/ha/indexes', method, body)
            self.assertEqual(code,409,raw)
            self.assertEqual(json.loads(raw)['message'],'This operation is not available on a high-availability index')
        # Reads bypass mutation refusal: 404 rather than a query-extraction400
        # or method405 independently proves these private controls are unmounted.
        self.assertEqual(request(engine.base+'/internal/ha/status')[0],404)
        self.assertEqual(request(engine.base+'/internal/ha/indexes')[0],404)
        self.assertFalse((self.root/'no-auth'/'docs').exists())
        self.assertEqual(json.loads((self.root/'no-auth'/'.ha-indexes.json').read_text())['indexes'], {})

    def test_below_floor_runtime_rebuild_without_engine_restart(self):
        if self.store.real_s3: self.skipTest('covered-log cleanup fixture is local only')
        writer = self.engine('writer')
        follower = self.engine(promote=False,
            extra_env={'FLAPJACK_HA_POLL_INTERVAL_MS': '600000'})
        self.assertEqual(self.status(follower)['last_applied_slot'], 1)
        self.assertEqual(self.batch(writer, [{'objectID': 'covered', 'marker': 'accepted'}])[0], 200)
        snapshot = api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        self.assertEqual(snapshot['log_number'], 2)
        self.publish_positive_floor(snapshot, 2)
        self.assertIn(self.remote(f"log/{self.identities['docs']}/{2:020}", 'DELETE')[0], (200, 204))
        self.assertEqual(self.promote(follower, 2)[0], 409)
        state = self.status(follower)
        self.assertEqual(state['state'], 'needs_rebuild')
        self.assertIsNone(state['end_confirmed_at_ms'])
        self.assertEqual(self.remove_registration(follower)[0], 200)
        self.assertEqual(self.register(follower, self.registration_body())[0], 202)
        self.wait_registered(follower)
        self.assert_acknowledged_documents(follower, {'covered': {'marker': 'accepted'}})
        self.assertEqual(self.remote(f"log/{self.identities['docs']}/{1:020}")[0], 200)

    def test_cancelled_restore_cannot_publish_into_replacement_registration(self):
        writer = self.engine('writer')
        self.assertEqual(self.batch(writer, [{'objectID': 'old', 'marker': 'accepted'}])[0], 200)
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        proxy = self.proxy(); proxy.download_release.clear()
        follower = self.engine(proxy=proxy, promote=False,
            extra_env={'FLAPJACK_HA_INDEX_IDENTITIES': None})
        try:
            self.assertEqual(self.register(follower, self.registration_body())[0], 202)
            self.assertTrue(proxy.download_reached.wait(10))
            self.assertEqual(self.remove_registration(follower)[0], 200)
            replacement = self.registration_body(identity=self.identities['docs']+'-replacement')
            self.assertEqual(self.register(follower, replacement)[0], 202)
            self.wait_registered(follower)
        finally:
            proxy.download_release.set()
        time.sleep(.2)
        self.assertEqual(self.status(follower)['identity'], replacement['identity'])
        self.assertEqual(self.status(follower)['source_seq'], 0)
        self.assertEqual(request(follower.base+'/1/indexes/docs/old')[0], 404)
        self.assert_acknowledged_documents(writer, {'old': {'marker': 'accepted'}})

    def test_late_snapshot_stays_in_captured_registration_namespace(self):
        proxy = self.proxy()
        writer = self.engine(proxy=proxy)
        self.assertEqual(self.batch(writer, [{'objectID': 'old', 'marker': 'accepted'}])[0], 200)
        candidate = self.engine('candidate', promote=False)
        proxy.snapshot_reply_release.clear()
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            snapshot = pool.submit(request, writer.base+'/1/indexes/docs/snapshot', 'POST', {})
            try:
                self.assertTrue(proxy.snapshot_reply_reached.wait(10))
                self.assertEqual(self.promote(candidate, 2)[0], 200)
                self.assertEqual(self.remove_registration(writer)[0], 200)
                replacement = self.registration_body(identity=self.identities['docs']+'-replacement')
                self.assertEqual(self.register(writer, replacement)[0], 202)
                self.wait_registered(writer)
            finally:
                proxy.snapshot_reply_release.set()
            code, raw, _ = snapshot.result(timeout=30)
            self.assertEqual(code, 200, raw)
        response = json.loads(raw)
        self.assertTrue(response['key'].startswith('snapshots/'+self.identities['docs']+'/'))
        keys = self.registration_object_keys()
        self.assertIn(self.prefix+'/'+response['key']+'.json', keys)
        self.assertFalse(any('/snapshots/'+replacement['identity']+'/' in key for key in keys))
        self.assertEqual(self.status(writer)['source_seq'], 0)
        self.assertEqual(self.status(writer)['identity'], replacement['identity'])
        self.assertEqual(request(writer.base+'/1/indexes/docs/old')[0], 404)
        self.assert_acknowledged_documents(candidate, {'old': {'marker': 'accepted'}})

    def test_remove_wait_timeout_keeps_admitted_removal_alive(self):
        proxy = self.proxy()
        follower = self.engine(proxy=proxy, promote=False,
            extra_env={'FLAPJACK_HA_POLL_INTERVAL_MS': '600000'})
        proxy.read_reached.clear(); proxy.read_release.clear()
        try:
            code, raw, headers = self.remove_registration(follower)
            self.assertTrue(proxy.read_reached.is_set())
            self.assertEqual(code, 503, raw)
            self.assertNotIn('x-flapjack-write-ambiguous', {k.lower(): v for k,v in headers.items()})
        finally:
            proxy.read_release.set()
        deadline = time.monotonic()+10
        while request(follower.base+'/internal/ha/status?tenant_id=docs')[0] != 404:
            self.assertLess(time.monotonic(), deadline, 'timed-out waiter cancelled admitted removal')
            time.sleep(.02)
        self.assertFalse((self.root/'data'/'docs').exists())
        self.assertEqual(self.remove_registration(follower)[0], 404)

    def test_registration_metadata_failure_is_retryable_without_admitting_membership(self):
        engine = self.engine(promote=False)
        metadata = self.root/'data'/'.ha-indexes.json'
        saved = self.root/'data'/'.ha-indexes.saved'
        metadata.rename(saved); metadata.mkdir()
        body = self.registration_body('other', self.identities['docs']+'-other')
        try:
            code, raw, _ = self.register(engine, body)
            self.assertEqual(code, 503, raw)
            self.assertEqual(request(engine.base+'/internal/ha/status?tenant_id=other')[0], 404)
            self.assertFalse((self.root/'data'/'other').exists())
        finally:
            metadata.rmdir(); saved.rename(metadata)
        self.assertEqual(self.register(engine, body)[0], 202)
        self.wait_registered(engine, 'other')

    def test_one_follower_uses_two_persisted_bucket_namespaces_after_restart(self):
        if self.store.real_s3:
            self.skipTest('two buckets are local-store only')
        alternate, prefix = self.store.isolated_bucket_case(self._testMethodName + '-alternate-' + self.identities['docs'])
        self.assertNotEqual(alternate,self.bucket,'this fixture must exercise two distinct buckets')
        first = self.engine('first', extra_env={'FLAPJACK_HA_INDEX_IDENTITIES': json.dumps({'docs': self.identities['docs']})})
        second = self.engine('second', extra_env={'FLAPJACK_S3_BUCKET': alternate, 'FLAPJACK_S3_REGION': 'eu-west-1', 'FLAPJACK_HA_S3_PREFIX': prefix,
            'FLAPJACK_HA_INDEX_IDENTITIES': json.dumps({'second': self.identities['second']})})
        self.assertEqual(self.batch(first, [{'objectID': 'one', 'marker': 'first-bucket'}])[0], 200)
        self.assertEqual(self.batch(second, [{'objectID': 'two', 'marker': 'second-bucket'}], 'second')[0], 200)
        api(first.base, '/1/indexes/docs/snapshot', 'POST', {})
        api(second.base, '/1/indexes/second/snapshot', 'POST', {})
        empty = {'FLAPJACK_HA_INDEX_IDENTITIES': None}
        follower = self.engine(promote=False, extra_env=empty)
        bodies = [self.registration_body(), {**self.registration_body('second'), 'bucket': alternate, 'region': 'eu-west-1', 'prefix': prefix}]
        for body in bodies:
            code, raw, _ = self.register(follower, body)
            self.assertEqual(code, 202, raw)
            self.wait_registered(follower, body['tenant_id'])
        self.assertEqual(api(follower.base, '/1/indexes/docs/one')['marker'], 'first-bucket')
        self.assertEqual(api(follower.base, '/1/indexes/second/two')['marker'], 'second-bucket')
        self.assertEqual(self.batch(first, [{'objectID': 'tail', 'marker': 'first-tail'}])[0], 200)
        self.assertEqual(self.batch(second, [{'objectID': 'tail', 'marker': 'second-tail'}], 'second')[0], 200)
        # Keep the registry, lose both trees: startup must restore snapshots and
        # replay from each stored tuple rather than from the engine defaults.
        follower.close()
        for tenant in ('docs', 'second'):
            shutil.rmtree(self.root/'data'/tenant)
        follower = self.engine(promote=False, extra_env=empty)
        states = {tenant: self.wait_registered(follower, tenant) for tenant in ('docs', 'second')}
        for tenant, object_id, marker in [('docs', 'one', 'first-bucket'), ('second', 'two', 'second-bucket'),
                                          ('docs', 'tail', 'first-tail'), ('second', 'tail', 'second-tail')]:
            code, raw, _ = request(follower.base+'/1/indexes/'+tenant+'/'+object_id)
            if code != 200 or json.loads(raw).get('marker') != marker:
                self.stop_for_safety('accepted write lost', {'tenant': tenant, 'objectID': object_id, 'status': code})
        self.measurements['two_buckets'] = {'applied_slots': {tenant: s['last_applied_slot'] for tenant, s in states.items()},
            'distinct_buckets': 2, 'restored_documents_verified': 4}

    def test_snapshot_duty_moves_between_running_engines(self):
        a_proxy, b_proxy = self.proxy(), self.proxy()
        settings = {'FLAPJACK_SNAPSHOT_INTERVAL': '1', 'FLAPJACK_HA_SNAPSHOT_MAX_AGE_SECS': '1'}
        writer = self.engine('writer', proxy=a_proxy, extra_env=settings)
        follower = self.engine('follower', proxy=b_proxy, promote=False, extra_env=settings)
        self.assertEqual(self.batch(writer, [{'objectID': 'kept', 'marker': 'accepted'}])[0], 200)
        self.wait_document(follower, 'kept', {'marker': 'accepted'})
        # Explicit flags override the bootstrapped duty from the interval.
        for engine in (writer, follower):
            for tenant in self.identities:
                self.assertEqual(self.register(engine, self.registration_body(tenant, snapshots=False))[0], 202)
        def uploads(proxy):
            return sum(r['method']=='PUT' and r['path'].split('?',1)[0].endswith('.tar.gz') for r in proxy.snapshot_requests)
        time.sleep(2)  # allow already-started exports to finish
        quiet = [uploads(a_proxy), uploads(b_proxy)]
        time.sleep(2)
        self.assertEqual([uploads(a_proxy), uploads(b_proxy)], quiet)
        self.assertEqual(self.register(writer, self.registration_body(snapshots=True))[0], 202)
        self.assertEqual(self.batch(writer, [{'objectID': 'writer-duty', 'marker': 'new'}])[0], 200)
        deadline = time.monotonic()+15
        while uploads(a_proxy)==quiet[0]:
            self.assertLess(time.monotonic(), deadline, 'writer snapshot duty never started')
            time.sleep(.05)
        self.assertEqual(uploads(b_proxy), quiet[1])
        self.assertEqual(self.register(writer, self.registration_body(snapshots=False))[0], 202)
        time.sleep(2)
        stopped = uploads(a_proxy)
        self.assertEqual(self.register(follower, self.registration_body(snapshots=True))[0], 202)
        self.assertEqual(self.batch(writer, [{'objectID': 'follower-duty', 'marker': 'new'}])[0], 200)
        self.wait_document(follower, 'follower-duty', {'marker': 'new'})
        deadline = time.monotonic()+15
        searches = 0
        while uploads(b_proxy)==quiet[1]:
            self.assertEqual(request(writer.base+'/1/indexes/second/query', 'POST', {'query': ''})[0], 200)
            searches += 1
            self.assertLess(time.monotonic(), deadline, 'follower snapshot duty never started')
            time.sleep(.05)
        time.sleep(2)
        self.assertEqual(uploads(a_proxy), stopped)
        self.assertEqual(api(follower.base, '/1/indexes/docs/kept')['marker'], 'accepted')
        self.measurements['snapshot_duty'] = {'writer_uploads': stopped-quiet[0],
            'follower_uploads': uploads(b_proxy)-quiet[1], 'failed_other_index_searches': 0, 'other_index_searches': searches}

    def test_runtime_snapshot_flag_works_with_zero_legacy_interval(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy, promote=False, extra_env={
            'FLAPJACK_HA_INDEX_IDENTITIES': None, 'FLAPJACK_SNAPSHOT_INTERVAL': '0',
            'FLAPJACK_HA_SNAPSHOT_MAX_AGE_SECS': '1'})
        started = time.monotonic()
        self.assertEqual(self.register(engine, self.registration_body(snapshots=True))[0], 202)
        self.wait_registered(engine)
        api(engine.base, '/internal/ha/promote', 'POST', {'tenant_id': 'docs', 'promotion_number': 1})
        code,raw,_=self.batch(engine, [{'objectID': 'scheduled', 'marker': 'accepted'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(engine,json.loads(raw)['taskID'])
        deadline = time.monotonic()+75
        note_prefix = self.prefix+'/snapshots/'+self.identities['docs']+'/'
        while not any(key.startswith(note_prefix) and key.endswith('.tar.gz.json')
                      for key in self.registration_object_keys()):
            self.assertLess(time.monotonic(), deadline, 'runtime duty had no scheduler with legacy interval zero')
            time.sleep(.2)
        self.assert_acknowledged_documents(engine, {'scheduled': {'marker': 'accepted'}})
        self.measurements['zero_interval_runtime_snapshot'] = {
            'register_to_published_note_seconds': time.monotonic()-started,
            'configured_legacy_interval': 0, 'snapshot_notes_published': 1, 'missing_accepted': 0}

    def test_registration_rejects_unsafe_storage_before_persisting(self):
        engine = self.engine(promote=False, extra_env={'FLAPJACK_HA_INDEX_IDENTITIES': None})
        body = self.registration_body('new', self.identities['docs']+'-new')
        for field, value in [('bucket', ''), ('bucket', '../escape'), ('region', ''), ('region', 'bad/region'), ('bucket', '.'), ('bucket', '..')]:
            with self.subTest(field=field, value=value):
                code, raw, _ = self.register(engine, {**body, field: value})
                self.assertEqual(code, 400, raw)
                self.assertEqual(request(engine.base+'/internal/ha/status?tenant_id=new')[0], 404)
                self.assertFalse((self.root/'data'/'new').exists())
                registry = json.loads((self.root/'data'/'.ha-indexes.json').read_text())
                self.assertNotIn('new', registry['indexes'])
