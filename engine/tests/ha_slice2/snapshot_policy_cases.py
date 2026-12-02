"""Local proofs of scheduled snapshot policy and immutable retention."""
import json
import time
from pathlib import Path
from step1_probe import api, request


class SnapshotPolicyCases:
    def snapshot_keys(self):
        return [key for key in self.registration_object_keys()
                if key.startswith(self.prefix+'/snapshots/'+self.identities['docs']+'/')]

    def wait_snapshot_notes(self, count, timeout=15):
        deadline=time.monotonic()+timeout
        while True:
            notes=[key for key in self.snapshot_keys() if key.endswith('.tar.gz.json')]
            if len(notes)==count:return notes
            self.assertLess(time.monotonic(),deadline,notes)
            time.sleep(.05)

    def test_snapshot_policy_idle_ten_checks_then_object_threshold_once(self):
        proxy=self.proxy()
        engine=self.engine(proxy=proxy,extra_env={'FLAPJACK_SNAPSHOT_INTERVAL':'1',
            'FLAPJACK_HA_SNAPSHOT_MAX_OBJECTS':'2','FLAPJACK_HA_SNAPSHOT_MAX_BYTES':'67108864',
            'FLAPJACK_HA_SNAPSHOT_MAX_AGE_SECS':'21600',
            'RUST_LOG':'warn,flapjack_http::ha_log=info,flapjack_http::background_tasks=debug',
            'FLAPJACK_HA_INDEX_IDENTITIES':json.dumps({'docs':self.identities['docs']})})
        # Startup takeover is one object; ten scheduled checks must stay idle.
        deadline=time.monotonic()+20
        while Path(engine.log.name).read_text().count('HA scheduled snapshot policy check')<10:
            self.assertLess(time.monotonic(),deadline,'ten scheduler checks did not run')
            time.sleep(.05)
        self.assertEqual(self.snapshot_keys(),[])
        for n in range(2):self.assertEqual(self.batch(engine,[{'objectID':str(n)}])[0],200)
        self.wait_snapshot_notes(1)
        time.sleep(2.1)
        self.assertEqual(len([k for k in self.snapshot_keys() if k.endswith('.json')]),1)
        self.measurements['snapshot_idle']={'idle_checks':10,'snapshots_before_threshold':0,
            'snapshots_after_threshold':1,'objects_after_takeover':2}

    def test_snapshot_policy_byte_and_registration_age_thresholds(self):
        for kind,settings in [('bytes',{'FLAPJACK_HA_SNAPSHOT_MAX_BYTES':'1000'}),
                              ('age',{'FLAPJACK_HA_SNAPSHOT_MAX_AGE_SECS':'1'})]:
            env={'FLAPJACK_SNAPSHOT_INTERVAL':'1','FLAPJACK_HA_SNAPSHOT_MAX_OBJECTS':'5000',
                'FLAPJACK_HA_SNAPSHOT_MAX_BYTES':'67108864','FLAPJACK_HA_SNAPSHOT_MAX_AGE_SECS':'21600',
                'FLAPJACK_HA_INDEX_IDENTITIES':json.dumps({'docs':self.identities['docs']}),**settings}
            engine=self.engine(kind,extra_env=env)
            self.assertEqual(self.batch(engine,[{'objectID':kind,'padding':'x'*1500}])[0],200)
            self.wait_snapshot_notes(1)
            engine.close()
            # Next specimen has a distinct immutable namespace.
            self.prefix+='/next'
        self.measurements['snapshot_thresholds']={'byte_trigger':1,'age_trigger':1}

    def test_snapshot_retention_keeps_two_complete_pairs_and_no_log_deletes(self):
        proxy=self.proxy();engine=self.engine(proxy=proxy)
        notes=[]
        for n in range(3):
            self.assertEqual(self.batch(engine,[{'objectID':str(n),'marker':str(n)}])[0],200)
            api(engine.base,'/1/indexes/docs/snapshot','POST',{})
            notes=self.snapshot_keys()
        events=proxy.snapshot_requests
        first_delete=next(i for i,event in enumerate(events) if event['method']=='DELETE')
        newest_note=sorted(key for key in notes if key.endswith('.json'))[-1]
        self.assertTrue(any(event['method']=='GET' and event['path'].split('?',1)[0].endswith('/'+newest_note)
                            and event.get('status')==200 for event in events[:first_delete]),
                        'cleanup preceded read-back of this publication')
        self.assertTrue(all('/snapshots/'+self.identities['docs']+'/' in event['path']
                            for event in events if event['method']=='DELETE'))
        self.assertEqual(len([k for k in notes if k.endswith('.json')]),2)
        self.assertEqual(len([k for k in notes if k.endswith('.tar.gz')]),2)
        expected=self.contents(engine)
        all_logs=self.logs(include_takeovers=True)
        self.assertEqual(len(all_logs),4)
        # Force each retained note to be selected without changing its bytes.
        latest=sorted(k for k in notes if k.endswith('.json'))[-1]
        code,wire,_=self.store.request('/'+self.bucket+'/'+latest)
        self.assertEqual(code,200)
        for which in ('newest','older'):
            if which=='older':self.assertIn(self.store.request('/'+self.bucket+'/'+latest,'DELETE')[0],(200,204))
            restored=self.engine('restore-'+which,promote=False)
            self.assert_acknowledged_documents(restored,expected)
            restored.close()
        self.assertEqual(len(self.logs(include_takeovers=True)),4)
        self.measurements['snapshot_retention']={'kept_pairs':2,'restore_copies_verified':2,'log_objects_preserved':4}

    def test_snapshot_cleanup_resumes_next_publish_after_kill_and_keeps_inflight_archive(self):
        import concurrent.futures
        import threading
        proxy=self.proxy();engine=self.engine(proxy=proxy)
        for n in range(2):
            self.assertEqual(self.batch(engine,[{'objectID':str(n)}])[0],200)
            api(engine.base,'/1/indexes/docs/snapshot','POST',{})
        inflight=self.prefix+'/snapshots/'+self.identities['docs']+'/inflight.tar.gz'
        self.assertEqual(self.store.request('/'+self.bucket+'/'+inflight,'PUT',b'incomplete',{'If-None-Match':'*'})[0],200)
        entered,release=threading.Event(),threading.Event()
        original=self.store.request
        def hold(path,method='GET',body=None,headers=None):
            if method=='DELETE' and '/snapshots/' in path:
                entered.set();release.wait(20)
                return 503,b'',{}
            return original(path,method,body,headers)
        self.store.request=hold
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                future=pool.submit(request,engine.base+'/1/indexes/docs/snapshot','POST',{})
                try:
                    self.assertTrue(entered.wait(10),'cleanup was not reached after third publish')
                    self.assertEqual(len([k for k in self.snapshot_keys() if k.endswith('.json')]),3)
                    engine.process.kill();engine.process.wait()
                finally:release.set()
                try:future.result(timeout=10)
                except OSError:pass
        finally:self.store.request=original;release.set()
        resumed=self.engine(proxy=proxy,promote=False)
        api(resumed.base,'/1/indexes/docs/snapshot','POST',{})
        keys=self.snapshot_keys()
        self.assertEqual(len([k for k in keys if k.endswith('.json')]),2)
        self.assertEqual(len([k for k in keys if k.endswith('.tar.gz') and k!=inflight]),2)
        self.assertIn(inflight,keys)
        self.assertEqual(len(self.logs(include_takeovers=True)),3)
        self.measurements['cleanup_crash']={'pairs_before_kill':3,'pairs_after_next_publish':2,
            'inflight_archive_preserved':1,'log_objects_preserved':3}

    def test_restore_reselects_newest_note_when_selected_archive_disappears(self):
        writer=self.engine('writer')
        self.assertEqual(self.batch(writer,[{'objectID':'before','marker':'kept'}])[0],200)
        first=api(writer.base,'/1/indexes/docs/snapshot','POST',{})
        proxy=self.proxy();original=self.store.request;injected=[]
        def vanish(path,method='GET',body=None,headers=None):
            if method=='GET' and path.split('?',1)[0].endswith(first['key']) and not injected:
                injected.append(path)
                self.assertEqual(self.batch(writer,[{'objectID':'after','marker':'kept'}])[0],200)
                api(writer.base,'/1/indexes/docs/snapshot','POST',{})
                for key in [first['key'],first['key']+'.json']:
                    self.assertIn(original('/'+self.bucket+'/'+self.prefix+'/'+key,'DELETE')[0],(200,204))
            return original(path,method,body,headers)
        self.store.request=vanish
        try:follower=self.engine(proxy=proxy,promote=False)
        finally:self.store.request=original
        self.assertEqual(len(injected),1)
        self.assert_acknowledged_documents(follower,{'before':{'marker':'kept'},'after':{'marker':'kept'}})
        self.measurements['snapshot_disappeared']={'deleted_selected_pair':1,'accepted_documents_restored':2}

    def test_restore_reselects_newest_note_after_interrupted_download_body(self):
        writer=self.engine('writer')
        self.assertEqual(self.batch(writer,[{'objectID':'before','marker':'kept'}])[0],200)
        first=api(writer.base,'/1/indexes/docs/snapshot','POST',{})
        proxy=self.proxy();original=self.store.request;injected=[]
        def vanish(path,method='GET',body=None,headers=None):
            response=original(path,method,body,headers)
            if method=='GET' and path.split('?',1)[0].endswith(first['key']) and not injected:
                self.assertEqual(response[0],200)
                injected.append(path)
                self.assertEqual(self.batch(writer,[{'objectID':'after','marker':'kept'}])[0],200)
                api(writer.base,'/1/indexes/docs/snapshot','POST',{})
                for key in [first['key'],first['key']+'.json']:
                    self.assertIn(original('/'+self.bucket+'/'+self.prefix+'/'+key,'DELETE')[0],(200,204))
                proxy.truncate_snapshot_downloads=1
            return response
        self.store.request=vanish
        try:follower=self.engine(proxy=proxy,promote=False)
        finally:self.store.request=original
        self.assertEqual(len(injected),1)
        self.assertEqual(sum(bool(event.get('truncated')) for event in proxy.snapshot_requests),1)
        self.assert_acknowledged_documents(follower,{'before':{'marker':'kept'},'after':{'marker':'kept'}})
        self.measurements['snapshot_interrupted_body']={'truncated_downloads':1,'accepted_documents_restored':2}
