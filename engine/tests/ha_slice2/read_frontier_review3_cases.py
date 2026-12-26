"""Real-engine regressions for concurrent frontiers and counted warnings."""
import concurrent.futures
import json
import re
import threading
import time
from pathlib import Path
from urllib.parse import parse_qsl, urlsplit
from step1_probe import api, request


def log_identity(path, identities):
    parsed = urlsplit(path)
    scope = parsed.path + '/' + dict(parse_qsl(parsed.query)).get('prefix', '')
    return next((identity for identity in identities if '/log/'+identity+'/' in '/'+scope), None)


class ObservedReads:
    def __init__(self, store, delay_ms=0):
        self.store=store;self.delay_ms=delay_ms;self.lock=threading.Lock()
        self.calls=0;self.active=0;self.maximum=0

    def request(self,path,method='GET',body=None,headers=None):
        counted=method in ('GET','HEAD')
        if counted:
            with self.lock:
                self.calls+=1;self.active+=1;self.maximum=max(self.maximum,self.active)
        try:
            if counted and self.delay_ms:time.sleep(self.delay_ms/1000)
            return self.store.request(path,method,body,headers)
        finally:
            if counted:
                with self.lock:self.active-=1


class ReadFrontierReview3Cases:
    def frontier_pair(self,indexes=1,records=1,delay_ms=0):
        seed=self.identities['docs'];names=['docs']+[f'frontier{i}' for i in range(1,indexes)]
        self.identities={name:f'{seed}-{i}' for i,name in enumerate(names)}
        quiet={'FLAPJACK_HA_POLL_INTERVAL_MS':'60000'}
        writer=self.engine(extra_env=quiet);tasks={}
        for name in names:
            rows=[{'objectID':f'hit-{i}','marker':name} for i in range(records)]
            code,raw,_=self.batch(writer,rows,name);self.assertEqual(code,200,raw)
            tasks[name]=json.loads(raw)['taskID'];self.wait_settings_published(writer,tasks[name],name)
        proxy=self.proxy();follower=self.engine('review3-follower',proxy=proxy,promote=False,extra_env=quiet)
        for name in names:
            self.assertEqual(api(follower.base,f'/1/indexes/{name}/hit-0'),{'objectID':'hit-0','marker':name})
            self.wait_settings_published(follower,tasks[name],name)
        observed=ObservedReads(proxy.store,delay_ms);proxy.store=observed
        return names,writer,follower,proxy,observed,tasks

    def test_read_frontier_bare_numeric_miss_on_healthy_follower_matches_main_404(self):
        _,_,follower,_,observed,tasks=self.frontier_pair();before=observed.calls
        code,raw,_=request(follower.base+f'/1/task/{tasks["docs"]}')
        self.assertEqual(code,404,raw)
        self.assertEqual(observed.calls,before,'bare ownership must not fan out')

    def test_read_frontier_sixty_five_indexes_bare_and_invisible_tasks_are_404(self):
        keys={}
        for label,folder in (('writer','data'),('follower','review3-follower')):
            setup=self.engine(folder,enabled=False,promote=False)
            code,raw,_=request(setup.base+'/1/keys','POST',{'acl':['search'],'indexes':['not-visible']})
            self.assertEqual(code,200,'local restricted-key fixture failed')
            keys[label]=json.loads(raw)['key'];setup.close()
        _,writer,follower,_,observed,tasks=self.frontier_pair(indexes=65)
        # A writer-issued local alias is still readable by its authorized caller.
        control=api(writer.base,f'/1/task/{tasks["docs"]}')
        self.assertEqual((control['status'],control['pendingTask']),('published',False))
        unknown=9_000_000_000_000_000_000;answers={};before=observed.calls
        for label,engine in (('writer',writer),('follower',follower)):
            for kind,number,headers in (
                ('unknown',unknown,None),
                ('invisible',tasks['docs'],{'X-Algolia-API-Key':keys[label]})):
                code,raw,_=request(engine.base+f'/1/task/{number}',headers=headers)
                answers[label+'_'+kind]={'status':code,'body':json.loads(raw)}
                with self.subTest(copy=label,task=kind):self.assertEqual(code,404,raw)
        self.measurements['frontier_65_task_namespace']={'first_answers':answers,'writer_known_alias':control,
            'follower_backend_reads':observed.calls-before}
        self.assertEqual(observed.calls,before,'bare task ownership must not fan out')

    def test_read_frontier_native_failed_group_starts_no_queued_index(self):
        names,_,follower,_,observed,_=self.frontier_pair(indexes=9)
        first=set(self.identities[name] for name in names[:8]);dead=self.identities[names[0]]
        reached=threading.Event();release=threading.Event();lock=threading.Lock();started=set();late=set()
        previous=observed.store
        class GateFirstGroup:
            def request(inner,path,method='GET',body=None,headers=None):
                identity=log_identity(path,self.identities.values()) if method=='GET' else None
                if identity:
                    with lock:
                        started.add(identity)
                        if identity not in first:late.add(identity)
                        if first.issubset(started):reached.set()
                    if identity==dead:
                        if not reached.wait(2):raise RuntimeError('eight native probes did not reach the phase barrier')
                        return 403,b'',{}
                    if identity in first and not release.wait(2):raise RuntimeError('native probes were not released')
                return previous.request(path,method,body,headers)
        observed.store=GateFirstGroup()
        try:
            code,raw,headers=request(follower.base+'/1/indexes/*/objects','POST',{'requests':[
                {'indexName':name,'objectID':'queued-absent'} for name in names]},timeout=2)
            queued=api(follower.base,f'/internal/ha/status?tenant_id={names[8]}')
            self.measurements['frontier_native_queue_cancel']={'status':code,'active_group_reached':reached.is_set(),
                'started_native_indexes':len(started),'queued_indexes_started':len(late),
                'queued_native_request_epochs':queued['test_read_frontier_requested']}
            self.assertTrue(reached.is_set(),'fixture must start eight real native proofs with one still queued')
            self.assertEqual(code,503,raw)
            self.assertEqual({k.lower():v for k,v in headers.items()}.get('retry-after'),'1')
            self.assertEqual(queued['test_read_frontier_requested'],0,'queued proof enqueued after failure')
            self.assertFalse(late,'queued index reached the native store after failure')
        finally:release.set()

    def test_read_frontier_three_primaries_multiget_back_to_back(self):
        names,_,follower,_,observed,_=self.frontier_pair(indexes=3,delay_ms=15);replies=[]
        for _ in range(3):
            started=time.monotonic()
            code,raw,_=request(follower.base+'/1/indexes/*/objects','POST',{'requests':[
                {'indexName':name,'objectID':'absent'} for name in names]})
            replies.append({'status':code,'body':json.loads(raw),'elapsed_ms':(time.monotonic()-started)*1000})
        self.measurements['frontier_three_primaries']={'first_replies':replies,'backend_reads':observed.calls,
            'maximum_simultaneous_backend_reads':observed.maximum,'delay_each_read_ms':15}
        for reply in replies:
            self.assertEqual(reply['status'],200,reply);self.assertEqual(reply['body']['results'],[None]*3)

    def test_read_frontier_nine_delayed_indexes_each_get_a_fresh_budget(self):
        names,_,follower,_,observed,_=self.frontier_pair(indexes=9,delay_ms=20)
        started=time.monotonic()
        code,raw,_=request(follower.base+'/1/indexes/*/objects','POST',{'requests':[
            {'indexName':name,'objectID':'absent'} for name in names]},timeout=3)
        self.measurements['frontier_nine_delayed']={'status':code,
            'elapsed_ms':(time.monotonic()-started)*1000,'delay_each_read_ms':20,
            'maximum_simultaneous_backend_reads':observed.maximum,'backend_reads':observed.calls}
        self.assertEqual(code,200,raw);self.assertEqual(json.loads(raw)['results'],[None]*9)
        self.assertEqual(observed.calls,18,'two LISTs per missed index, no failed GET')

    def test_read_frontier_sixty_four_indexes_bound_and_last_group_failure(self):
        names,_,follower,proxy,observed,_=self.frontier_pair(indexes=64,delay_ms=5)
        payload={'requests':[{'indexName':name,'objectID':'absent'} for name in names]}
        started=time.monotonic()
        code,raw,_=request(follower.base+'/1/indexes/*/objects','POST',payload,timeout=5)
        healthy={'status':code,'elapsed_ms':(time.monotonic()-started)*1000,
            'maximum_simultaneous_backend_reads':observed.maximum,'backend_reads':observed.calls}
        self.measurements['frontier_sixty_four']={'healthy':healthy,'probe_bound_per_request':8}
        self.assertEqual(code,200,raw);self.assertEqual(json.loads(raw)['results'],[None]*64)
        self.assertLessEqual(observed.maximum,8,'one request must run no more than eight index proofs')
        self.assertEqual(observed.calls,128,'exactly one two-read proof per index')
        dead=self.identities[names[56]];failed=threading.Event();first_refusal=[]
        previous=observed.store
        class RefuseLastGroup:
            def request(inner,path,method='GET',body=None,headers=None):
                if method=='GET' and log_identity(path,[dead])==dead:
                    if not first_refusal:first_refusal.append(time.monotonic())
                    failed.set();return 503,b'',{}
                return previous.request(path,method,body,headers)
        observed.store=RefuseLastGroup()
        started=time.monotonic()
        code,raw,headers=request(follower.base+'/1/indexes/*/objects','POST',payload,timeout=5)
        failure={'status':code,'elapsed_ms':(time.monotonic()-started)*1000,
            'dead_index_position':56,'refused_store_read':failed.is_set(),
            'response_after_first_refused_store_read_ms':(time.monotonic()-first_refusal[0])*1000 if first_refusal else None}
        self.measurements['frontier_sixty_four']['last_group_failure']=failure
        self.assertTrue(failed.is_set(),'fixture must reach the dead index in the last group')
        self.assertEqual(code,503,raw)
        self.assertEqual({k.lower():v for k,v in headers.items()}.get('retry-after'),'1')

    def test_read_frontier_thousand_id_multiget_half_missing_back_to_back(self):
        _,_,follower,_,observed,_=self.frontier_pair(records=500,delay_ms=15);requests=[];expected=[]
        for i in range(500):
            requests.extend([{'indexName':'docs','objectID':f'missing-{i}'},{'indexName':'docs','objectID':f'hit-{i}'}])
            expected.extend([None,{'objectID':f'hit-{i}','marker':'docs'}])
        replies=[]
        for _ in range(2):
            started=time.monotonic();code,raw,_=request(follower.base+'/1/indexes/*/objects','POST',{'requests':requests})
            body=json.loads(raw);replies.append({'status':code,'elapsed_ms':(time.monotonic()-started)*1000})
            self.assertEqual(code,200,body);self.assertEqual(body['results'],expected)
        self.measurements['frontier_thousand_half_missing']={'replies':replies,'backend_reads':observed.calls}
        self.assertEqual(observed.calls,4,'one two-read proof per index per request, not per missing id')

    def test_read_frontier_fixed_phase_arrivals_have_zero_refusals(self):
        _,_,follower,proxy,_,_=self.frontier_pair();cycles=[]
        for i in range(12):
            before=self.status(follower)['test_read_frontier_requested']
            reached=threading.Event();release=threading.Event();lock=threading.Lock();armed=[True]
            def first_probe(path):
                with lock:first=armed[0];armed[0]=False
                if first:
                    reached.set()
                    if not release.wait(2):raise RuntimeError('phase probe was not released')
            proxy.before_log_list=first_probe
            def miss():
                started=time.monotonic();code,_,_=request(follower.base+'/1/indexes/docs/phase-absent',timeout=2)
                return {'status':code,'elapsed_ms':(time.monotonic()-started)*1000}
            with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
                leading=pool.submit(miss)
                try:
                    self.assertTrue(reached.wait(2),'leading fresh probe did not start')
                    trailing=pool.submit(miss)
                    observed=api(follower.base,'/internal/ha/status?tenant_id=docs&'
                        f'test_wait_read_frontier_requested={before+2}')
                    self.assertGreaterEqual(observed['test_read_frontier_requested'],before+2,
                        'phase barrier must observe the trailing native epoch')
                finally:release.set()
                a,b=leading.result(),trailing.result()
            proxy.before_log_list=None
            cycles.append({'cycle':i,'leading':a,'trailing':b,'trailing_queued_before_release':True})
        self.measurements['frontier_fixed_phase']={'cycles':cycles,
            'leading_refusals':sum(c['leading']['status']!=404 for c in cycles),
            'trailing_refusals':sum(c['trailing']['status']!=404 for c in cycles)}
        self.assertTrue(all(c['leading']['status']==404 and c['trailing']['status']==404 for c in cycles),cycles)

    def test_read_frontier_failed_probe_warning_is_counted_and_throttled(self):
        _,_,follower,proxy,_,_=self.frontier_pair()
        log=Path(follower.log.name);offset=log.stat().st_size;proxy.read_error=True;replies=[]
        for _ in range(12):
            code,raw,headers=request(follower.base+'/1/indexes/docs/failing-absent',timeout=2)
            replies.append(code);self.assertEqual(code,503,raw)
            self.assertEqual({k.lower():v for k,v in headers.items()}.get('retry-after'),'1')
        threading.Event().wait(5.1)
        code,raw,_=request(follower.base+'/1/indexes/docs/failing-absent',timeout=2)
        replies.append(code);self.assertEqual(code,503,raw);deadline=time.monotonic()+.5
        while True:
            text=log.read_text()[offset:]
            warnings=[line for line in text.splitlines() if 'WARN' in line and
                ('HA follower did not advance' in line or 'HA object-store transport' in line)]
            counts=[int(n) for line in warnings for n in re.findall(r'failures=(\d+)',line)]
            if len(counts)>=2 or time.monotonic()>=deadline:break
            threading.Event().wait(.005)
        self.measurements['frontier_warning_bound']={'http_statuses':replies,'warning_lines':warnings,
            'reported_failure_counts':counts,'interval_ms':5000}
        self.assertLessEqual(len(warnings),2,warnings)
        self.assertGreater(max(counts,default=0),1,'suppressed probe failures must be aggregated into a later warning')

    def test_read_frontier_eight_index_and_concurrent_multiget_store_rate(self):
        names,writer,follower,_,observed,_=self.frontier_pair(indexes=8,delay_ms=5);measurements={}
        for mode in ('single','multi'):
            before=self.status(follower)['s3'];writer_before=self.status(writer)['s3']
            calls_before=observed.calls;started=time.monotonic();finish=started+2;barrier=threading.Barrier(8)
            def client(index):
                answers=[];barrier.wait(timeout=5)
                while time.monotonic()<finish:
                    at=time.monotonic()
                    if mode=='single':code,_,_=request(follower.base+f'/1/indexes/{names[index]}/rate-absent',timeout=2)
                    else:code,_,_=request(follower.base+'/1/indexes/*/objects','POST',{'requests':[
                        {'indexName':name,'objectID':'rate-absent'} for name in names]},timeout=2)
                    answers.append({'status':code,'elapsed_ms':(time.monotonic()-at)*1000})
                return answers
            with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:clients=list(pool.map(client,range(8)))
            elapsed=time.monotonic()-started;after=self.status(follower)['s3'];writer_after=self.status(writer)['s3']
            measurements[mode]={'seconds':elapsed,'clients':8,'indexes':8,'raw_clients':clients,
                'calls':{k:after[k]-before[k] for k in ('get_requests','list_requests','put_requests')},
                'writer_calls':{k:writer_after[k]-writer_before[k] for k in ('get_requests','list_requests','put_requests')},
                'backend_read_calls':observed.calls-calls_before,'logical_calls_per_second':(observed.calls-calls_before)/elapsed,
                'maximum_simultaneous_backend_reads':observed.maximum,'global_cross_index_cap':None}
        self.measurements['frontier_eight_index_load']=measurements
        for mode,measurement in measurements.items():
            expected=404 if mode=='single' else 200
            self.assertTrue(all(a['status']==expected for client in measurement['raw_clients'] for a in client),measurement)
