"""Local HTTP regressions for ordered recovery and repeated object IDs."""
import concurrent.futures
import json
import shutil
import time
from http_proof import Proof
from large import wait_for_published
from step1_probe import api, request


class ReviewProof(Proof):
    maxDiff = None
    def contents(self, engine):
        result = api(engine.base, '/1/indexes/docs/query', 'POST', {'query': '', 'hitsPerPage': 1000})
        hits = result['hits']
        self.assertEqual(result['nbHits'], len(hits))
        self.assertEqual(len({h['objectID'] for h in hits}), len(hits), 'duplicate physical documents')
        return {h['objectID']: {k: v for k, v in h.items() if k not in ('_highlightResult', '_snippetResult')} for h in hits}

    def restore_equals_primary(self, engine):
        expected = self.contents(engine)
        evidence = self.output / self._testMethodName
        evidence.mkdir(parents=True,exist_ok=True)
        (evidence / 'primary.json').write_text(json.dumps(expected,indent=2)+'\n')
        (evidence / 'source-log.json').write_text(json.dumps(self.logs(),indent=2)+'\n')
        if self._testMethodName == 'test_review_concurrent_reused_ids_snapshot_tail_and_loss':
            reads = {f'id-{i}':request(engine.base+f'/1/indexes/docs/id-{i}')[0:2] for i in range(8)}
            (evidence / 'primary-direct.json').write_text(json.dumps({k:[v[0],v[1].decode()] for k,v in reads.items()},indent=2)+'\n')
        engine.process.kill()
        engine.process.wait()
        shutil.rmtree(self.root / 'data')
        actual = self.contents(self.engine('fresh'))
        evidence = self.output / self._testMethodName
        evidence.mkdir(parents=True,exist_ok=True)
        (evidence / 'primary.json').write_text(json.dumps(expected,indent=2)+'\n')
        (evidence / 'restored.json').write_text(json.dumps(actual,indent=2)+'\n')
        self.assertEqual(actual, expected)

    def test_review_duplicate_client_saves_last_wins(self):
        engine = self.engine()
        status, body, _ = self.batch(engine, [{'objectID': 'same', 'marker': 'first'}, {'objectID': 'same', 'marker': 'last', 'price':0.84551240822557006, 'tags':['one','two'], 'available':True}])
        self.assertEqual(status, 200)
        wait_for_published(engine.base,json.loads(body)['taskID'],timeout=15)
        self.assertEqual(json.loads(body)['objectIDs'], ['same', 'same'])
        self.assertEqual(api(engine.base, '/1/indexes/docs/query', 'POST', {'query': '', 'hitsPerPage': 10})['nbHits'], 1)
        self.assertEqual(api(engine.base, '/1/indexes/docs/same')['marker'], 'last')
        self.restore_equals_primary(engine)

    def test_review_flag_off_duplicates_including_partial_updates(self):
        engine = self.engine(enabled=False)
        self.assertEqual(self.batch(engine, [{'objectID': 'same', 'marker': 'first'}, {'objectID': 'same', 'marker': 'last'}])[0], 200)
        self.assertEqual(api(engine.base, '/1/indexes/docs/query', 'POST', {'query': '', 'hitsPerPage': 10})['nbHits'], 1)
        self.assertEqual(api(engine.base, '/1/indexes/docs/same')['marker'], 'last')
        response = api(engine.base, '/1/indexes/docs/batch', 'POST', {'requests': [
            {'action': 'addObject', 'body': {'objectID': 'new', 'x': 'saved'}},
            {'action': 'partialUpdateObject', 'body': {'objectID': 'new', 'y': 'partial'}}]})
        self.assertEqual(response['objectIDs'], ['new', 'new'])
        self.assertEqual(api(engine.base,'/1/indexes/docs/new')['x'],'saved')
        rows=api(engine.base,'/internal/ops?tenant_id=docs&since_seq=0')['ops']
        bodies=[row['payload']['body'] for row in rows if row['payload'].get('objectID')=='new']
        self.assertEqual(bodies,[{'_id':'new','x':'saved','y':'partial'}])

    def test_review_mixed_batch_preserves_request_order(self):
        engine = self.engine()
        status,raw,_=request(engine.base + '/1/indexes/docs/batch', 'POST', {'requests': [
            {'action': 'addObject', 'body': {'objectID': 'same', 'marker': 'present'}},
            {'action': 'deleteObject', 'body': {'objectID': 'same'}}]})
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
        self.assertEqual(request(engine.base + '/1/indexes/docs/same')[0], 404)
        self.restore_equals_primary(engine)

    def test_review_ordered_backlog_repeated_ids_and_503_retry(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy)
        proxy.mode = 'interrupt'
        first = {'objectID': 'retry', 'marker': 'identical'}
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            held = pool.submit(self.batch, engine, [first])
            deadline = time.monotonic() + 10
            while not proxy.puts:
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.01)
            futures = []
            for value in range(2):
                futures.append(pool.submit(self.batch, engine, [{'objectID': 'repeat', 'marker': str(value)}]))
                time.sleep(.2)
            futures.append(pool.submit(self.batch, engine, [{'objectID':'save-delete','marker':'save'}]))
            time.sleep(.3)
            futures.append(pool.submit(request, engine.base + '/1/indexes/docs/save-delete', 'DELETE'))
            futures.append(pool.submit(request, engine.base + '/1/indexes/docs/delete-save', 'DELETE'))
            time.sleep(.3)
            futures.append(pool.submit(self.batch, engine, [{'objectID':'delete-save','marker':'save'}]))
            self.assertEqual(held.result()[0], 503)
            for future in futures:
                self.assertEqual(future.result()[0], 503)
        proxy.mode = 'normal'
        status,raw,_=self.batch(engine,[first]);self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
        self.assertTrue(any(sum(e['op_type'] == 'upsert' and e['payload'].get('body', {}).get('_id') == 'repeat' for e in obj['entries']) >= 2 for obj in self.logs()))
        for oid, order in [('save-delete',['upsert','delete']),('delete-save',['delete','upsert'])]:
            self.assertTrue(any([e['op_type'] for e in obj['entries'] if e['payload'].get('objectID') == oid] == order for obj in self.logs()), oid)
        self.assertEqual(self.contents(engine), {
            'retry': {'objectID':'retry','marker':'identical'},
            'repeat': {'objectID':'repeat','marker':'1'},
            'delete-save': {'objectID':'delete-save','marker':'save'}})
        self.restore_equals_primary(engine)

    def test_review_concurrent_reused_ids_snapshot_tail_and_loss(self):
        engine = self.engine()
        status,raw,_=self.batch(engine,[{'objectID':f'id-{i}','marker':'seed'} for i in range(8)])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
        for round_number in range(3):
            api(engine.base, '/1/indexes/docs/snapshot', 'POST', {})
            def writer(worker):
                for turn in range(20):
                    oid = f'id-{(turn + worker) % 8}'
                    status,raw,_ = self.batch(engine, [{'objectID': oid, 'marker': f'{round_number}-{worker}-{turn}'}]) if (turn + worker) % 3 else request(engine.base + '/1/indexes/docs/' + oid, 'DELETE')
                    self.assertEqual(status, 200)
                return json.loads(raw)['taskID']
            with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
                last_tasks=list(pool.map(writer, range(4)))
            for task in last_tasks:
                wait_for_published(engine.base,task,timeout=15)
            expected = {}
            for obj in self.logs():
                for entry in obj['entries']:
                    oid = entry['payload']['objectID']
                    if entry['op_type'] == 'delete':
                        expected.pop(oid,None)
                    else:
                        body = entry['payload']['body']
                        expected[oid] = {'objectID':oid, **{k:v for k,v in body.items() if k!='_id'}}
            self.assertEqual(self.contents(engine), expected, f'primary reader diverged in round {round_number}')
        self.restore_equals_primary(engine)

    def test_review_pool_reuses_connections_and_replaces_server_close(self):
        proxy = self.proxy()
        proxy.close_every = 37
        engine = self.engine(proxy=proxy, extra_env={'FLAPJACK_WRITE_QUEUE_BATCH_SIZE': '1'})
        before = proxy.connections
        for number in range(300):
            status,raw,_=self.batch(engine,[{'objectID':f'pool-{number}','marker':'pool'}])
            self.assertEqual(status,200,raw)
        opened = proxy.connections - before
        self.assertLess(opened, 60, f'opened {opened} connections for 300 writes')
        self.assertGreater(proxy.server_closes, 0, 'server-close path was not exercised')
        self.measurements['pool'] = {'writes': 300, 'connections': opened, 'server_close_every_requests': 37, 'server_closes':proxy.server_closes}
        wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
        self.assertEqual(len(self.contents(engine)),300)
        self.assertEqual(len(self.logs()),300)

    def test_review_one_deadline_for_put_delete_then_save(self):
        import threading
        proxy = self.proxy()
        engine = self.engine(proxy=proxy)
        proxy.mode = 'interrupt'
        def release_delete():
            time.sleep(6)
            proxy.mode = 'block_upserts'
        thread = threading.Thread(target=release_delete)
        thread.start()
        started = time.monotonic()
        try:
            status, _, headers = request(engine.base + '/1/indexes/docs/deadline', 'PUT', {'marker': 'held'})
            elapsed = time.monotonic() - started
            self.assertEqual(status, 503)
            self.assertEqual(headers.get('x-flapjack-write-ambiguous'), 'true')
            self.assertLess(elapsed, 11, f'per-task deadline took {elapsed:.3f}s')
        finally:
            thread.join()
        self.measurements['request_deadline'] = {'elapsed_seconds': elapsed, 'status': status}

    def test_review_single_write_latency(self):
        import math
        import statistics
        result = {}
        for enabled in (False, True):
            engine = self.engine('latency-on' if enabled else 'latency-off', enabled=enabled,
                                 extra_env={'FLAPJACK_WRITE_QUEUE_BATCH_SIZE': '1'})
            samples = []
            for number in range(320):
                started = time.perf_counter()
                self.assertEqual(self.batch(engine, [{'objectID': f'latency-{number}', 'marker': 'x'*128}])[0], 200)
                if number >= 20:
                    samples.append((time.perf_counter()-started)*1000)
            ordered = sorted(samples)
            result['flag_on' if enabled else 'flag_off'] = {'samples': 300, 'mean_ms': statistics.mean(samples),
                **{key: ordered[math.ceil(fraction*len(ordered))-1] for key,fraction in
                   [('p50_ms',.5),('p95_ms',.95),('p99_ms',.99),('max_ms',1)]}}
            engine.close()
        result['label'] = self.store.label('release') + '; admin authentication; batch size 1; singleton document batches; 20 warmups then 300 samples'
        self.measurements['single_write_latency'] = result

    def test_review_clean_create_skips_read_uncertain_outcomes_read(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy, io_timeout=1500)
        startup_reads=len(proxy.reads)
        self.assertEqual(self.batch(engine,[{'objectID':'normal','marker':'normal'}])[0],200)
        clean=proxy.puts[-1]
        self.assertFalse(any(row['path']==clean['path'] and row['time']>=clean['time'] for row in proxy.reads[startup_reads:]))
        for mode in ('precondition_reply', 'drop_reply', 'timeout_reply'):
            proxy.mode = mode
            proxy.read_reached.clear()
            proxy.read_release.clear()
            before=len(proxy.reads)
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                future=pool.submit(self.batch,engine,[{'objectID':mode,'marker':mode}])
                try:
                    self.assertTrue(proxy.read_reached.wait(5),mode+' never settled by GET')
                    time.sleep(.1)
                    self.assertFalse(future.done(),mode+' confirmed before GET reply')
                finally:
                    proxy.read_release.set()
                response=future.result()
                self.assertEqual(response[0],200)
                confirmed_at=time.monotonic()
                created=proxy.puts[-1]
                self.assertTrue(any(row['path']==created['path'] and created['time']<=row['time']<confirmed_at for row in proxy.reads[before:]))
        proxy.mode = 'normal'
        wait_for_published(engine.base,json.loads(response[1])['taskID'],timeout=15)
        self.restore_equals_primary(engine)

    def test_review_snapshot_uses_own_timeout_and_reports_bounded_hold(self):
        proxy = self.proxy()
        engine = self.engine(proxy=proxy, extra_env={'FLAPJACK_REQUEST_TIMEOUT_SECS':'1'})
        code,raw,_=self.batch(engine, [{'objectID':'snapshot', 'marker':'data'}]);self.assertEqual(code,200,raw)
        deadline=time.monotonic()+15
        while api(engine.base,f"/1/indexes/docs/task/{json.loads(raw)['taskID']}")['status']!='published':
            self.assertLess(time.monotonic(),deadline);time.sleep(.02)
        proxy.mode = 'snapshot_delay'
        started = time.monotonic()
        snapshot = api(engine.base, '/1/indexes/docs/snapshot', 'POST', {})
        elapsed = time.monotonic()-started
        self.assertGreater(snapshot['write_quiesce_ms'],0)
        self.assertLessEqual(snapshot['write_quiesce_ms'],2000)
        self.assertGreaterEqual(snapshot['contents_seq'],snapshot['source_seq'])
        self.assertGreater(elapsed, 1, 'snapshot did not outlive the ordinary HTTP timeout')
        self.measurements['snapshot_timeout_and_hold'] = {
            'ordinary_http_timeout_seconds': 1,
            'snapshot_timeout_seconds': 1800,
            'elapsed_seconds': elapsed,
            'snapshot_hold_seconds': snapshot['write_quiesce_ms']/1000,
            'snapshot_export_seconds': snapshot['snapshot_export_ms']/1000,
            'snapshot_upload_seconds': snapshot['snapshot_upload_ms']/1000,
            'status': 200,
        }
        proxy.mode = 'normal'
        self.restore_equals_primary(engine)

    def test_measure_client_batch_deadline(self):
        from batch_limit import measure
        result = measure(self)
        self.assertFalse(result.get('boundary_not_found',False), 'no refusal inside tested range')
        self.assertTrue(any(row['confirmed_within_10s'] for row in result['trials']))
        self.assertTrue(any(row['status']==503 for row in result['trials']))
