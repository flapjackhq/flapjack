"""An ACKed writer read must not become authoritative absence on its survivor."""
import json
import threading
import time
from step1_probe import api, request


class ReadFrontierCases:
    def test_read_frontier_writer_death_never_turns_visible_object_into_absence(self):
        writer = self.engine()
        proxy = self.proxy()
        survivor = self.engine('read-frontier-survivor', proxy=proxy, promote=False)
        blocked = threading.Event()
        identity = self.identities['docs']

        def observed_refusal(path):
            if proxy.read_error and '/log/' + identity + '/' in path:
                blocked.set()

        proxy.before_log_get = observed_refusal
        proxy.read_error = True
        self.assertTrue(blocked.wait(10), 'fixture: survivor must observe a refused log read')
        body = {'objectID': 'seen-before-death', 'marker': 'acknowledged-and-read'}
        status, raw, _ = self.batch(writer, [body])
        self.assertEqual(status, 200, raw)
        number = json.loads(raw)['taskID']
        # Pipeline ACK can precede native APPLY. Establish the named fixture
        # boundary (writer task published and object200) BEFORE killing it;
        # survivor first answers below are never retried before saving them.
        self.wait_settings_published(writer, number)
        self.assertEqual(api(writer.base, '/1/indexes/docs/seen-before-death'), body)
        writer_task = api(writer.base, f'/1/indexes/docs/task/{number}')
        self.assertEqual(writer_task['status'], 'published')
        self.assertFalse(writer_task['pendingTask'])
        self.assertLess(self.status(survivor)['source_seq'], self.status(writer)['source_seq'],
                        'fixture: the survivor must still be behind this ACK')
        killed_pid = writer.process.pid
        writer.process.kill()
        writer.process.wait(10)
        reads = [
            ('object', '/1/indexes/docs/seen-before-death', 'GET', None),
            ('multi', '/1/indexes/*/objects', 'POST', {'requests': [
                {'indexName': 'docs', 'objectID': 'seen-before-death'}]}),
            ('scoped-task', f'/1/indexes/docs/task/{number}', 'GET', None),
            ('global-task', f'/1/task/{number}', 'GET', None),
            ('canonical-task', f'/1/task/task_docs_{number}', 'GET', None),
        ]
        answers = {}
        for name, path, method, payload in reads:
            started = time.monotonic()
            code, wire, headers = request(survivor.base + path, method, payload, timeout=2)
            answers[name] = {'status': code, 'body': json.loads(wire),
                             'elapsed_ms': (time.monotonic() - started) * 1000,
                             'retry_after': {k.lower(): v for k, v in headers.items()}.get('retry-after')}
        # Recovery is a fixture control, not a retry that erases the first
        # response. All first answers below must still satisfy the contract.
        proxy.read_error = False
        self.wait_document(survivor, body['objectID'], body)
        recovered = api(survivor.base, '/1/indexes/docs/seen-before-death')
        for path in [f'/1/indexes/docs/task/{number}', f'/1/task/task_docs_{number}']:
            task = api(survivor.base, path)
            self.assertEqual((task['status'], task['pendingTask']), ('published', False))
        self.measurements['read_frontier_writer_death'] = {
            'killed_owned_writer_pid': killed_pid, 'writer_object': body,
            'writer_task': writer_task, 'first_survivor_answers': answers,
            'recovered_survivor_object': recovered,
        }
        # KNOWN LIMIT C2 (flapjack-jl39): replay has no global numeric alias.
        # Restore this row to the (200, 503) assertion when jl39 lands.
        self.assertEqual(answers['global-task']['status'], 404, answers['global-task'])
        for name, answer in answers.items():
            if name == 'global-task':
                continue
            with self.subTest(read=name):
                self.assertIn(answer['status'], (200, 503), answer)
                if answer['status'] == 503:
                    self.assertEqual(answer['retry_after'], '1', answer)
                elif name == 'object':
                    self.assertEqual(answer['body'], body)
                elif name == 'multi':
                    self.assertEqual(answer['body']['results'], [body])
                else:
                    self.assertEqual(answer['body']['status'], 'published', answer)
                    self.assertFalse(answer['body']['pendingTask'], answer)

    def test_read_frontier_fresh_absence_alias_filter_and_hit_cost(self):
        import base64
        import hashlib
        import hmac
        import statistics
        import psutil
        from urllib.parse import urlencode

        # This disposable key is created locally before HA key administration
        # is disabled; neither it nor its derived value is written to evidence.
        setup = self.engine('frontier-healthy', enabled=False, promote=False)
        code, raw, _ = request(setup.base + '/1/keys', 'POST', {
            'acl': ['search'], 'indexes': ['docs', 'price-a']})
        self.assertEqual(code, 200, 'fixture key creation')
        parent = json.loads(raw)['key']
        params = urlencode({'filters': 'category:keep'})
        signature = hmac.new(parent.encode(), params.encode(), hashlib.sha256).hexdigest()
        filtered = {'X-Algolia-API-Key': base64.b64encode((signature + params).encode()).decode()}
        setup.close()
        quiet = {'FLAPJACK_HA_POLL_INTERVAL_MS': '60000'}
        writer = self.engine(extra_env=quiet)
        self.configure_ha_views(writer)
        follower = self.engine('frontier-healthy', promote=False, extra_env=quiet)
        self.assertEqual(api(follower.base, '/1/indexes/price-a/low')['category'], 'keep')
        for path in ['/1/indexes/docs/mid', '/1/indexes/price-a/mid']:
            code, _, _ = request(follower.base + path, headers=filtered)
            self.assertEqual(code, 404, 'fresh proof must preserve key-filter absence')
        code, raw, _ = request(follower.base + '/1/indexes/*/objects', 'POST', {'requests': [
            {'indexName': 'price-a', 'objectID': 'low'},
            {'indexName': 'price-a', 'objectID': 'mid'}]}, headers=filtered)
        self.assertEqual(code, 200, raw)
        self.assertEqual([row['objectID'] if row else None for row in json.loads(raw)['results']], ['low', None])

        # Its cached startup End precedes this append. A miss must force a new
        # probe and replay instead of using that old End to certify absence.
        body = {'objectID': 'after-cached-end', 'category': 'keep', 'price': 7}
        code, raw, _ = self.batch(writer, [body])
        self.assertEqual(code, 200, raw)
        number = json.loads(raw)['taskID']
        self.wait_settings_published(writer, number)
        self.assertLess(self.status(follower)['source_seq'], self.status(writer)['source_seq'])
        code, raw, _ = request(follower.base + '/1/indexes/price-a/after-cached-end')
        self.assertIn(code, (200, 503), raw)
        if code == 200:
            self.assertEqual(json.loads(raw), body)
        self.wait_document(follower, body['objectID'], body)
        for path in [f'/1/indexes/docs/task/{number}', f'/1/task/task_docs_{number}']:
            answer = api(follower.base, path)
            self.assertEqual((answer['status'], answer['pendingTask']), ('published', False))

        # A key's one visible index does not bind a bare numeric ID to that
        # owner. Replay deliberately never installs global numeric aliases.
        code, _, headers = request(follower.base + f'/1/task/{number}', headers=filtered)
        self.assertEqual(code, 404, 'bare numeric ownership keeps the main response')

        before = self.status(follower)['s3']
        for _ in range(20):
            self.assertEqual(api(follower.base, '/1/indexes/price-a/low')['objectID'], 'low')
        after = self.status(follower)['s3']
        hit_calls = {name: after[name] - before[name] for name in ['get_requests', 'list_requests']}
        self.assertEqual(hit_calls, {'get_requests': 0, 'list_requests': 0})
        latency = {}
        store_calls = {}
        process_cpu = {}
        for label, engine in [('writer_local', writer), ('follower_fresh', follower)]:
            before = self.status(engine)['s3']
            process = psutil.Process(engine.process.pid)
            cpu_before = sum(process.cpu_times()[:2])
            samples = []
            for _ in range(20):
                started = time.monotonic()
                code, _, _ = request(engine.base + '/1/indexes/docs/never-existed')
                samples.append((time.monotonic() - started) * 1000)
                self.assertEqual(code, 404, f'healthy {label} miss')
            process_cpu[label] = (sum(process.cpu_times()[:2]) - cpu_before) * 1000
            after = self.status(engine)['s3']
            latency[label] = {'median_ms': statistics.median(samples), 'p95_ms': sorted(samples)[18]}
            store_calls[label] = {name: after[name] - before[name] for name in ['get_requests', 'list_requests']}
        before = self.status(follower)['s3']
        missing = [{'indexName': 'docs', 'objectID': f'absent-{i}'} for i in range(100)]
        answer = api(follower.base, '/1/indexes/*/objects', 'POST', {'requests': missing})
        self.assertEqual(answer['results'], [None] * 100)
        after = self.status(follower)['s3']
        batch_calls = {name: after[name] - before[name] for name in ['get_requests', 'list_requests']}
        self.assertEqual(batch_calls, {'get_requests': 1, 'list_requests': 2})
        # Reopen this same synthetic native index with HA disabled: the
        # ordinary lookup is the unchanged absence path, on identical bytes.
        follower.close()
        ordinary = self.engine('frontier-healthy', enabled=False, promote=False)
        self.assertEqual(api(ordinary.base, '/1/indexes/docs/low')['objectID'], 'low')
        process = psutil.Process(ordinary.process.pid)
        cpu_before = sum(process.cpu_times()[:2])
        samples = []
        for _ in range(20):
            started = time.monotonic()
            self.assertEqual(request(ordinary.base + '/1/indexes/docs/never-existed')[0], 404)
            samples.append((time.monotonic() - started) * 1000)
        latency['ordinary_same_index_ha_off'] = {'median_ms': statistics.median(samples), 'p95_ms': sorted(samples)[18]}
        process_cpu['ordinary_same_index_ha_off'] = (sum(process.cpu_times()[:2]) - cpu_before) * 1000
        self.measurements['read_frontier_healthy_local_first_look'] = {
            'samples_each': 20,
            'same_binary_loopback_seaweedfs_not_production': True,
            'latency': latency, 'store_calls_total': store_calls,
            'engine_cpu_ms_total': process_cpu,
            'twenty_hits_added_store_calls': hit_calls, 'hundred_missing_ids_store_calls': batch_calls,
        }

    def test_read_frontier_missing_middle_with_higher_slot_is_retryable(self):
        follower = self.engine(promote=False, extra_env={'FLAPJACK_HA_POLL_INTERVAL_MS': '60000'})
        identity = self.identities['docs']
        key = f'log/{identity}/{2:020}'
        # No customer writes exist in this fixture. The missing middle slot 1
        # and injected higher slot 2 must never masquerade as an empty log.
        code, _, _ = self.remote(key, 'PUT', b'local-hole-sentinel', {'If-None-Match': '*'})
        self.assertEqual(code, 200)
        code, _, headers = request(follower.base + '/1/indexes/docs/never-present')
        self.assertEqual(code, 503)
        self.assertEqual({k.lower(): v for k, v in headers.items()}.get('retry-after'), '1')
        # Remove only the synthetic unacknowledged sentinel. An otherwise
        # identical prefix must now establish fresh authoritative absence.
        self.assertIn(self.remote(key, 'DELETE')[0], (200, 204))
        self.assertEqual(request(follower.base + '/1/indexes/docs/never-present')[0], 404)
