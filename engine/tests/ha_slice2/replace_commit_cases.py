"""A replacement publishes one whole native reader generation."""
import json
from step1_probe import request


class ReplaceCommitCases:
    def replace_commit_call(self, engine, identity, parts):
        return request(engine.base + '/internal/ha/replace', 'POST',
                       {'tenant_id': 'docs', 'id': identity, 'parts': parts}, timeout=180)

    def replacement_commit_rows(self):
        return [row for obj in self.logs() for row in obj['entries']
                if row['op_type'] == 'replace_commit']

    def test_ha_replace_commit_checks_parts_and_duplicate_uses_one_row(self):
        writer = self.engine()
        self.assertEqual(self.batch(writer, [{'objectID': 'old', 'gen': 'old'}])[0], 200)
        records = [{'objectID': 'new', 'gen': 'new', 'value': 1},
                   {'objectID': 'new', 'gen': 'new', 'value': 2}]
        self.assertEqual(self.replace_stage_call(writer, 'commit-a', 0, records)[0], 200)
        before = self.logs()
        for identity, parts in [('unknown', 1), ('commit-a', 2), ('commit-a', 0)]:
            code, raw, _ = self.replace_commit_call(writer, identity, parts)
            self.assertEqual(code, 409, raw)
            self.assertEqual(self.logs(), before)
        code, raw, _ = self.replace_commit_call(writer, 'commit-a', 1)
        self.assertEqual(code, 200, raw)
        expected = {'new': {'objectID': 'new', 'gen': 'new', 'value': 2}}
        self.assertEqual(self.replacement_contents(writer), expected)
        self.assertEqual(len(self.replacement_commit_rows()), 1)
        marker = self.replacement_parts('data')
        self.assertEqual(set(marker), {'committed'})
        self.assertEqual(json.loads(marker['committed'])['id'], 'commit-a')
        before = self.logs()
        self.assertEqual(self.replace_commit_call(writer, 'commit-a', 1)[0], 200)
        self.assertEqual(self.replace_commit_call(writer, 'commit-a', 2)[0], 409)
        self.assertEqual(self.replace_stage_call(writer, 'commit-a', 0, records)[0], 409)
        self.assertEqual(self.logs(), before)
        fresh = self.engine('commit-fresh', promote=False)
        self.assertEqual(self.replacement_contents(fresh), expected)
        self.assertEqual(set(self.replacement_parts('commit-fresh')), {'committed'})

    def stage_replacement_records(self, engine, identity, records):
        for part, start in enumerate(range(0, len(records), 1000)):
            code, raw, _ = self.replace_stage_call(engine, identity, part, records[start:start+1000])
            self.assertEqual(code, 200, raw)
        return (len(records)+999)//1000

    def test_ha_replace_commit_queries_keep_one_generation_and_match_ordered_save(self):
        import concurrent.futures
        import threading
        import time
        from step1_probe import api
        writer = self.engine()
        settings = self.metadata_call(writer, 'PUT', 'settings', {
            'attributesForFaceting': ['gen'], 'paginationLimitedTo': 10000,
            'replicas': ['commit-view']})
        self.wait_settings_published(writer, settings['taskID'])
        old = [{'objectID': f'row-{i}', 'gen': 'old', 'value': i} for i in range(4000)]
        for start in range(0, len(old), 500):
            self.assertEqual(self.batch(writer, old[start:start+500])[0], 200)
        new = [{'objectID': f'row-{i}', 'gen': 'new', 'value': i} for i in range(1500, 6500)]
        staged = new + [{**new[0], 'value': 'last-copy'}]
        parts = self.stage_replacement_records(writer, 'whole', staged)
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        follower = self.engine('atomic-follower', promote=False)
        self.wait_replacement_parts('atomic-follower', self.replacement_parts('data'))
        self.assertEqual(self.batch(writer, [{'objectID': 'row-0', 'gen': 'old', 'value': 'before'}])[0], 200)
        errors = []
        samples = []
        done = threading.Event()
        def monitor(engine, tenant):
            while not done.is_set():
                try:
                    code, raw, _ = request(engine.base + f'/1/indexes/{tenant}/query', 'POST',
                                           {'query': '', 'facets': ['gen'], 'hitsPerPage': 1000})
                    if code != 200:
                        errors.append({'status': code, 'body': raw.decode()}); return
                    result = json.loads(raw)
                    generation = {4000: 'old', 5000: 'new'}.get(result['nbHits'])
                    expected_facets = {generation: result['nbHits']} if generation else None
                    if generation is None or result.get('facets', {}).get('gen') != expected_facets or not result['hits'] or any(hit.get('gen') != generation for hit in result['hits']):
                        errors.append({'mixed': True, 'count': result['nbHits'], 'facets': result.get('facets'),
                                       'first_generations': [hit.get('gen') for hit in result['hits'][:10]]}); return
                    samples.append({'copy': tenant + engine.base, 'gen': generation})
                except Exception as error:
                    errors.append({'error': str(error)}); return
                time.sleep(.005)
        with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
            monitors = [pool.submit(monitor, writer, 'docs'), pool.submit(monitor, follower, 'docs'),
                        pool.submit(monitor, follower, 'commit-view')]
            try:
                copies = ['docs'+writer.base, 'docs'+follower.base, 'commit-view'+follower.base]
                deadline = time.monotonic()+20
                while not all(any(s['copy']==copy and s['gen']=='old' for s in samples) for copy in copies):
                    if errors: break
                    self.assertLess(time.monotonic(), deadline, 'initial queries did not prime every cache')
                    time.sleep(.005)
                code, raw, _ = self.replace_commit_call(writer, 'whole', parts)
                self.assertEqual(code, 200, raw)
                deadline = time.monotonic()+20
                while not all(any(s['copy']==copy and s['gen']=='new' for s in samples) for copy in copies):
                    if errors: break
                    self.assertLess(time.monotonic(), deadline, 'follower did not publish replacement')
                    time.sleep(.005)
            finally:
                done.set()
                for future in monitors: future.result(timeout=20)
        if any(error.get('mixed') for error in errors):
            self.stop_for_safety('mixed or empty atomic search result', errors)
        self.assertEqual(errors, [])
        for engine, tenant in [(writer, 'docs'), (follower, 'docs'), (follower, 'commit-view')]:
            for generation in ['old', 'new']:
                self.assertTrue(any(s['copy']==tenant+engine.base and s['gen']==generation for s in samples), (tenant,generation,samples))
        expected = {record['objectID']: record for record in staged}
        self.assertEqual(self.replacement_contents(writer), expected)
        self.assertEqual(self.replacement_contents(follower), expected)
        ordinary = self.engine('ordered-control', enabled=False)
        self.assertEqual(self.batch(ordinary, [old[0]])[0], 200)
        settings = self.metadata_call(ordinary, 'PUT', 'settings', {'paginationLimitedTo': 10000})
        self.wait_settings_published(ordinary, settings['taskID'])
        self.assertEqual(request(ordinary.base+'/1/indexes/docs/clear', 'POST', {})[0], 200)
        for start in range(0, len(staged), 500):
            self.assertEqual(self.batch(ordinary, staged[start:start+500])[0], 200)
        self.assertEqual(self.replacement_contents(ordinary), expected)
        self.assertEqual(self.batch(writer, [{'objectID': 'after', 'gen': 'after'}])[0], 200)
        expected['after'] = {'objectID': 'after', 'gen': 'after'}
        fresh = self.engine('atomic-fresh', promote=False)
        self.assertEqual(self.replacement_contents(fresh), expected)
        self.assertEqual(len(self.replacement_commit_rows()), 1)
        self.measurements['atomic_generation'] = {'old_documents':4000, 'new_documents':5000,
            'shared_object_ids':2500, 'staged_duplicate_last_wins':True, 'successful_samples':len(samples),
            'copies_monitored':3, 'mixed_or_empty_responses':0}

    def replacement_commit_crash(self, phase):
        import concurrent.futures
        import time
        from pathlib import Path
        gate = self.root / 'commit-effect'
        writer = self.engine(extra_env={'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(gate),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': phase, 'TOKIO_WORKER_THREADS': '4'})
        self.assertEqual(self.batch(writer, [{'objectID':'old','gen':'old'}])[0],200)
        records = [{'objectID':'new','gen':'new'}]
        self.stage_replacement_records(writer,'crash',records)
        before = int((self.root/'data/docs/committed_seq').read_text())
        gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(self.replace_commit_call,writer,'crash',1)
            deadline = time.monotonic()+20
            while not gate.with_suffix('.reached').exists():
                self.assertFalse(pending.done(), pending.result() if pending.done() else '')
                self.assertLess(time.monotonic(),deadline,'commit checkpoint not reached')
                time.sleep(.01)
            seen = self.replacement_contents(writer)
            expected_gen = 'old' if phase=='before_commit' else 'new'
            if set(seen) != {expected_gen} or any(row['gen']!=expected_gen for row in seen.values()):
                self.stop_for_safety('mixed or empty atomic search result', {'phase':phase,'rows':seen})
            watermark = int((self.root/'data/docs/committed_seq').read_text())
            self.assertEqual(watermark>before,phase=='after_watermark')
            self.assertTrue((self.root/'data/docs/replace/crash/0').is_file())
            writer.process.kill(); writer.process.wait()
            try:self.assertNotEqual(pending.result(timeout=10)[0],200)
            except (OSError,ConnectionError):pass
        restarted = self.engine('data')
        self.assertEqual(self.replacement_contents(restarted), {'new':records[0]})
        self.assertEqual(self.replace_commit_call(restarted,'crash',1)[0],200)
        self.assertEqual(len(self.replacement_commit_rows()),1)
        self.assertEqual(set(self.replacement_parts('data')),{'committed'})

    def test_ha_replace_commit_restart_before_native_commit(self):
        self.replacement_commit_crash('before_commit')

    def test_ha_replace_commit_restart_after_native_commit(self):
        self.replacement_commit_crash('after_commit')

    def test_ha_replace_commit_restart_after_watermark_before_cleanup(self):
        self.replacement_commit_crash('after_watermark')

    def test_ha_replace_commit_promoted_stage_and_queued_duplicate_add_one_row(self):
        import concurrent.futures
        import time
        gate=self.root/'promoted-commit'
        old=self.engine()
        self.assertEqual(self.batch(old,[{'objectID':'old','gen':'old'}])[0],200)
        self.stage_replacement_records(old,'promoted',[{'objectID':'new','gen':'new'}])
        writer=self.engine('next-writer',promote=False,extra_env={
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE':str(gate),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE':'before_commit','TOKIO_WORKER_THREADS':'4'})
        self.assertEqual(self.replacement_contents(writer),{'old':{'objectID':'old','gen':'old'}})
        self.assertEqual(self.promote(writer,2)[0],200)
        gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            first=pool.submit(self.replace_commit_call,writer,'promoted',1)
            try:
                deadline=time.monotonic()+20
                while not gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(),deadline,'promoted commit checkpoint missing')
                    time.sleep(.01)
                second=pool.submit(self.replace_commit_call,writer,'promoted',1)
                time.sleep(.1)
                self.assertFalse(second.done(),'duplicate escaped first queued commit')
            finally:gate.with_suffix('.release').write_text('release')
            for result in (first,second):
                code,raw,_=result.result(timeout=30);self.assertEqual(code,200,raw)
        self.assertEqual(self.replacement_contents(writer),{'new':{'objectID':'new','gen':'new'}})
        self.assertEqual(self.replace_commit_call(writer,'promoted',1)[0],200)
        self.assertEqual(len(self.replacement_commit_rows()),1)
        code,raw,_=self.replace_commit_call(old,'promoted',1)
        if code==200:self.stop_for_safety('success from a stale writer',{'body':raw.decode()})
        self.assertEqual(code,503,raw)

    def test_ha_replace_commit_uncertain_reply_needs_original_row_confirmation(self):
        proxy=self.proxy()
        writer=self.engine(proxy=proxy,extra_env={'FLAPJACK_HA_ACK_TIMEOUT_MS':'1500'})
        self.assertEqual(self.batch(writer,[{'objectID':'old','gen':'old'}])[0],200)
        self.stage_replacement_records(writer,'uncertain',[{'objectID':'new','gen':'new'}])
        proxy.mode='interrupt'
        self.assertEqual(self.replace_commit_call(writer,'uncertain',1)[0],503)
        self.assertEqual(self.replace_commit_call(writer,'uncertain',1)[0],503)
        self.assertEqual(self.replacement_commit_rows(),[])
        proxy.mode='normal'
        code,raw,_=self.replace_commit_call(writer,'uncertain',1)
        self.assertEqual(code,200,raw)
        self.assertEqual(len(self.replacement_commit_rows()),1)
        fresh=self.engine('confirmed-fresh',promote=False)
        self.assertEqual(self.replacement_contents(fresh),{'new':{'objectID':'new','gen':'new'}})

    def test_ha_replace_commit_100000_records_reports_wait_and_live_status(self):
        import concurrent.futures
        import threading
        import time
        writer=self.engine(extra_env={'TOKIO_WORKER_THREADS':'4'})
        self.assertEqual(self.batch(writer,[{'objectID':'old','gen':'old'}])[0],200)
        records=[{'objectID':str(i),'gen':'new'} for i in range(100000)]
        parts=self.stage_replacement_records(writer,'large',records)
        done=threading.Event();status_times=[];write_times=[];errors=[]
        def statuses():
            while not done.is_set():
                start=time.monotonic()
                try:
                    code,raw,_=request(writer.base+'/internal/ha/status?tenant_id=docs',timeout=2)
                    if code!=200:errors.append({'status':code,'body':raw.decode()})
                except Exception as error:errors.append({'status_error':str(error)})
                status_times.append(time.monotonic()-start);time.sleep(.01)
        def writes():
            while not done.is_set():
                start=time.monotonic()
                code,raw,_=self.batch(writer,[{'objectID':'probe','gen':'probe'}])
                write_times.append(time.monotonic()-start)
                if code not in (200,503):errors.append({'write_status':code,'body':raw.decode()})
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            status=pool.submit(statuses);write=pool.submit(writes)
            try:
                start=time.monotonic();code,raw,_=self.replace_commit_call(writer,'large',parts)
                seconds=time.monotonic()-start;self.assertEqual(code,200,raw)
            finally:
                done.set();status.result(timeout=20);write.result(timeout=20)
        self.assertEqual(errors,[])
        self.assertGreater(len(status_times),1)
        self.assertTrue(write_times)
        code,raw,_=self.batch(writer,[{'objectID':'after-large','gen':'after'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        from step1_probe import api
        self.assertEqual(api(writer.base,'/1/indexes/docs/after-large')['gen'],'after')
        result=api(writer.base,'/1/indexes/docs/query','POST',{'query':'','hitsPerPage':0})
        self.assertIn(result['nbHits'],(100001,100002))
        self.measurements['atomic_commit_local_100000']={'label':'local debug engine and local store',
            'documents':100000,'commit_call_seconds':seconds,'longest_write_wait_seconds':max(write_times),
            'status_calls':len(status_times),'longest_status_seconds':max(status_times),'status_failures':0}

    def test_ha_replace_commit_missing_part_stops_restart_instead_of_skipping_row(self):
        import concurrent.futures
        import time
        from pathlib import Path
        gate=self.root/'missing-commit'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE':str(gate),
            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE':'before_commit','TOKIO_WORKER_THREADS':'4'})
        self.assertEqual(self.batch(writer,[{'objectID':'old','gen':'old'}])[0],200)
        self.stage_replacement_records(writer,'missing',[{'objectID':'new','gen':'new'}])
        gate.with_suffix('.armed').write_text('arm')
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending=pool.submit(self.replace_commit_call,writer,'missing',1)
            deadline=time.monotonic()+20
            while not gate.with_suffix('.reached').exists():
                self.assertLess(time.monotonic(),deadline,'commit checkpoint missing')
                time.sleep(.01)
            writer.process.kill();writer.process.wait()
            try:self.assertNotEqual(pending.result(timeout=10)[0],200)
            except (OSError,ConnectionError):pass
        (self.root/'data/docs/replace/missing/0').unlink()
        try:
            broken=self.engine('data',promote=False,startup_timeout=15)
        except RuntimeError as error:
            self.assertNotIn('engine startup timed out',str(error),'startup must explicitly refuse damaged recovery')
        else:
            self.assertEqual(self.status(broken)['state'],'needs_rebuild')
            self.assertNotEqual(self.batch(broken,[{'objectID':'must-refuse'}])[0],200)
        self.assertEqual(self.replacement_commit_rows(),[],'unapplied commit was certified despite its missing part')
