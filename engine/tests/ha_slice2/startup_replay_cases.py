"""Existing-disk startup replay: real numbered objects, exact state and counts."""
import concurrent.futures
import threading
import hashlib
import json
import re
import time
import uuid
import urllib3
from pathlib import Path
from step1_probe import api


def encoded(value):
    return json.dumps(value, separators=(',', ':'), ensure_ascii=False).encode()


class StartupReplayCases:
    def startup_backlog(self, indexes, slots, same_id=False, document_bytes=0):
        if self.store.real_s3:
            self.skipTest('synthetic delayed replay fixtures use the local store only')
        self.identities = {f'replay-{i:02}': uuid.uuid4().hex for i in range(indexes)}
        seed = self.engine(promote=False)
        seed.close()
        objects = []
        for tenant_number, (tenant, identity) in enumerate(self.identities.items()):
            previous = ''
            writer = uuid.uuid4().hex
            for number in range(slots + 1):
                entries = [] if number == 0 else [{
                    'seq': number, 'timestamp_ms': 1700000000000 + number,
                    'node_id': 'local-replay-fixture', 'tenant_id': tenant, 'op_type': 'upsert',
                    'payload': {'objectID': 'shared' if same_id else str(number),
                                'body': {'_id': 'shared' if same_id else str(number), 'ordinal': number,
                                         **({'blob': 'x' * document_bytes} if document_bytes else {})},
                                '_flapjack_ha_task': {'number': tenant_number * slots + number,
                                    'ordinal': 0, 'total': 1, 'eligible': True}}}]
                obj = {'format': 1, 'record_type': 'takeover' if number == 0 else 'batch',
                       'index_identity': identity, 'tenant_id': tenant, 'slot': number + 1,
                       'batch_id': uuid.uuid4().hex, 'digest': hashlib.sha256(encoded(entries)).hexdigest(),
                       'promotion_number': 1, 'writer_id': writer, 'previous_hash': previous,
                       'entries': entries}
                wire = encoded(obj)
                objects.append((f'log/{identity}/{number + 1:020}', wire))
                previous = hashlib.sha256(wire).hexdigest()
        # Bulk setup precedes timing. Reuse sockets instead of exhausting the
        # host's ephemeral ports while creating tens of thousands of objects.
        transport = urllib3.PoolManager(num_pools=1, maxsize=16, block=True, retries=False)
        def create(item):
            key, wire = item
            url = f'{self.store.endpoint}/{self.bucket}/{self.prefix}/{key}'
            response = transport.request('PUT', url, body=wire, headers={'If-None-Match': '*'},
                                         timeout=urllib3.Timeout(connect=10, read=60))
            self.assertEqual(response.status, 200, (key, response.status, response.data))
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
                list(pool.map(create, objects))
        finally:
            transport.clear()

    def startup_replay(self, indexes, slots, delay_ms, startup_timeout=60, same_id=False, document_bytes=0):
        self.startup_backlog(indexes, slots, same_id=same_id, document_bytes=document_bytes)
        proxy = self.proxy()
        observed, missing = {}, {}
        names = {identity: tenant for tenant, identity in self.identities.items()}
        observation_lock = threading.Lock()
        def observe(path):
            identity, number = path.split('/log/', 1)[1].split('?', 1)[0].split('/')
            with observation_lock:
                if int(number) == slots + 2:
                    missing[identity] = missing.get(identity, 0) + 1
                # Startup checks the first missing slot twice: prefetch and
                # authoritative End. Later background polls are not this phase.
                if int(number) != slots + 2 or missing[identity] <= 2:
                    tenant = names[identity]
                    observed[tenant] = observed.get(tenant, 0) + 1
            time.sleep(delay_ms / 1000)
        proxy.before_log_get = observe
        start = time.monotonic()
        resumed = self.engine(proxy=proxy, promote=False, startup_timeout=startup_timeout,
                              extra_env={'RUST_LOG': 'warn,flapjack::index::ha_log::roles=info'})
        elapsed = time.monotonic() - start
        for tenant in self.identities:
            result = api(resumed.base, f'/1/indexes/{tenant}/query', 'POST', {'query': '', 'hitsPerPage': 1})
            self.assertEqual(result['nbHits'], 1 if same_id else slots, tenant)
            object_id = 'shared' if same_id else str(slots)
            self.assertEqual(api(resumed.base, f'/1/indexes/{tenant}/{object_id}')['ordinal'], slots)
            status = api(resumed.base, '/internal/ha/status?tenant_id=' + tenant)
            self.assertEqual(status['last_applied_slot'], slots + 1, status)
        lines = [line for line in Path(resumed.log.name).read_text().splitlines()
                 if 'HA startup replay complete' in line]
        self.assertEqual(len(lines), indexes, lines)
        reports = {}
        for line in lines:
            values = dict(re.findall(r'(tenant|slots_applied|reads_made|seconds)=("[^"]+"|[^ ]+)', line))
            tenant = values['tenant'].strip('"')
            self.assertNotIn(tenant, reports)
            reports[tenant] = {'slots': int(values['slots_applied']), 'reads': int(values['reads_made']),
                               'seconds': float(values['seconds'])}
        self.assertEqual(set(reports), set(self.identities))
        for tenant, report in reports.items():
            self.assertEqual(report['slots'], slots + 1)
            self.assertEqual(report['reads'], observed[tenant])
            self.assertGreaterEqual(report['reads'], slots + 3)
            self.assertGreater(report['seconds'], 0)
        return {'local_store': True, 'indexes': indexes, 'data_slots_per_index': slots,
                'takeovers_per_index': 1, 'get_delay_ms': delay_ms,
                'startup_seconds': elapsed, 'per_index': reports}

    def test_ha_startup_replay_reports_counts_for_each_tenant(self):
        self.measurements['startup_replay'] = self.startup_replay(2, 4, 0)

    def test_ha_startup_replay_2000_delayed_slots_is_bounded_and_ordered(self):
        result = self.startup_replay(1, 2000, 50, startup_timeout=240)
        self.measurements['bounded_startup_replay'] = result
        self.assertLess(result['startup_seconds'], 45,
                        '2000 slots at 50 ms per GET must complete startup within 45 seconds')

    def test_ha_startup_replay_applies_repeated_ids_in_log_order(self):
        # Repeated IDs exercise ordered application separately: their native
        # applier commits between repeats, which is not the GET-throughput gate.
        self.measurements['startup_replay_order'] = self.startup_replay(1, 6, 0, same_id=True)

    def test_ha_startup_replays_another_index_while_the_first_fetch_is_held(self):
        self.startup_backlog(2, 4)
        proxy = self.proxy()
        first, second, release = threading.Event(), threading.Event(), threading.Event()
        def hold(path):
            if f"/log/{self.identities['replay-00']}/" in path:
                first.set()
                if not release.wait(15):
                    raise TimeoutError('startup fixture was not released')
            if f"/log/{self.identities['replay-01']}/" in path:
                second.set()
        proxy.before_log_get = hold
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            startup = pool.submit(self.engine, proxy=proxy, promote=False, io_timeout=10000)
            try:
                self.assertTrue(first.wait(5), 'first replay did not reach its held fetch')
                self.assertTrue(second.wait(5), 'another index cannot replay until the first finishes')
            finally:
                release.set()
                resumed = startup.result(timeout=20)
        for tenant in self.identities:
            self.assertEqual(api(resumed.base, f'/1/indexes/{tenant}/4')['ordinal'], 4)

    def test_ha_startup_replay_completes_every_bounded_group_before_listening(self):
        # More than one 8 MiB group must be covered by the completion report,
        # irrespective of how quickly the background follower could catch up.
        result = self.startup_replay(1, 12, 0, document_bytes=1024 * 1024)
        self.measurements['startup_replay_multiple_groups'] = result
        self.assertEqual(next(iter(result['per_index'].values()))['slots'], 13)

    def test_ha_startup_storage_error_ends_start_while_another_index_is_held(self):
        self.startup_backlog(2, 4)
        proxy = self.proxy()
        first, failed, release = threading.Event(), threading.Event(), threading.Event()
        def hold_or_fail(path):
            if f"/log/{self.identities['replay-00']}/" in path:
                first.set()
                if not release.wait(15):
                    raise TimeoutError('startup error fixture was not released')
                proxy.read_error = False
            elif f"/log/{self.identities['replay-01']}/" in path:
                if not first.wait(5):
                    raise TimeoutError('first index did not reach its held fetch before refusal')
                proxy.read_error = True
                failed.set()
        proxy.before_log_get = hold_or_fail
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            startup = pool.submit(self.engine, proxy=proxy, promote=False, io_timeout=10000)
            try:
                self.assertTrue(first.wait(5), 'first index did not reach its held fetch')
                self.assertTrue(failed.wait(5), 'second index did not reach storage refusal')
                # A storage failure ends startup, rather than waiting for an
                # unrelated index to finish a potentially unbounded catch-up.
                with self.assertRaises(RuntimeError):
                    startup.result(timeout=2)
            finally:
                release.set()
                try:
                    startup.result(timeout=20)
                except RuntimeError:
                    pass

    def test_ha_startup_stops_at_its_first_missing_slot_despite_new_arrivals(self):
        self.startup_backlog(1, 4)
        tenant, identity = next(iter(self.identities.items()))
        prefix = f'/{self.bucket}/{self.prefix}/log/{identity}/'
        original = self.store.request
        status, last_wire, _ = original(prefix + f'{5:020}')
        self.assertEqual(status, 200)
        tail = {'slot': 5, 'wire': last_wire}
        lock = threading.Lock()
        missing = threading.Event()
        churn = threading.Event()
        churn.set()

        def arrivals(path, method='GET', body=None, headers=None):
            response = original(path, method, body, headers)
            if method == 'GET' and path.startswith(prefix) and response[0] == 404:
                number = int(path.split('?', 1)[0].rsplit('/', 1)[1])
                with lock:
                    if churn.is_set() and number == tail['slot'] + 1:
                        previous = json.loads(tail['wire'])
                        seq = previous['entries'][-1]['seq'] + 1
                        entries = [{'seq': seq, 'timestamp_ms': 1700000000000 + seq,
                            'node_id': 'local-replay-fixture', 'tenant_id': tenant, 'op_type': 'upsert',
                            'payload': {'objectID': str(seq), 'body': {'_id': str(seq), 'ordinal': seq},
                                '_flapjack_ha_task': {'number': seq, 'ordinal': 0, 'total': 1, 'eligible': True}}}]
                        obj = {**previous, 'slot': number, 'batch_id': uuid.uuid4().hex,
                            'previous_hash': hashlib.sha256(tail['wire']).hexdigest(),
                            'digest': hashlib.sha256(encoded(entries)).hexdigest(), 'entries': entries}
                        wire = encoded(obj)
                        created = original(prefix + f'{number:020}', 'PUT', wire, {'If-None-Match': '*'})
                        self.assertEqual(created[0], 200)
                        tail.update(slot=number, wire=wire)
                        missing.set()
                # Preserve the actual 404 which preceded that new object. The
                # authoritative End probe will find it, but startup must not chase it.
            return response

        self.store.request = arrivals
        error, resumed = None, None
        try:
            resumed = self.engine(proxy=self.proxy(), promote=False, startup_timeout=5,
                extra_env={'RUST_LOG': 'warn,flapjack::index::ha_log::roles=info'})
        except RuntimeError as caught:
            error = caught
        finally:
            churn.clear()
            self.store.request = original
        self.assertTrue(missing.is_set(), 'no arrival was inserted after an actual missing-slot GET')
        self.assertIsNone(error, 'startup kept chasing new objects after its first missing slot: ' + str(error))
        for ordinal in range(1, 5):
            self.assertEqual(api(resumed.base, f'/1/indexes/{tenant}/{ordinal}')['ordinal'], ordinal)
        lines = [line for line in Path(resumed.log.name).read_text().splitlines()
                 if 'HA startup replay complete' in line]
        self.assertEqual(len(lines), 1, lines)
        self.assertIn('slots_applied=5 ', lines[0])
