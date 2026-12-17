"""HA metadata calls share the document log's durable total order."""
import concurrent.futures
import json
import os
import time
from pathlib import Path
from step1_probe import api, request


class MetadataCases:
    def assert_failed_task(self, code, raw):
        self.assertEqual(code,400,raw)
        self.assertEqual(json.loads(raw),{'message':'The task failed.','status':400,'code':'task_failed'})

    def metadata_call(self, engine, method, suffix, body=None, tenant='docs'):
        code,raw,_=request(engine.base+f'/1/indexes/{tenant}/'+suffix,method,body)
        self.assertEqual(code,200,raw)
        return json.loads(raw)

    def wait_settings_published(self, engine, task, tenant='docs', timeout=15):
        deadline=time.monotonic()+timeout
        while True:
            code,raw,_=request(engine.base+f'/1/indexes/{tenant}/task/{task}')
            self.assertEqual(code,200,raw)
            result=json.loads(raw)
            if result['status']=='published':return
            self.assertLess(time.monotonic(),deadline,result)
            time.sleep(.02)

    def metadata_view(self,engine):
        return {
            'settings':api(engine.base,'/1/indexes/docs/settings'),
            'rules':sorted(api(engine.base,'/1/indexes/docs/rules/search','POST',{'hitsPerPage':1000})['hits'],key=lambda r:r['objectID']),
            'synonyms':sorted(api(engine.base,'/1/indexes/docs/synonyms/search','POST',{'hitsPerPage':1000})['hits'],key=lambda r:r['objectID']),
            'documents':self.contents(engine),
            'facets':api(engine.base,'/1/indexes/docs/query','POST',{'query':'','facets':['brand']}).get('facets'),
        }

    def wait_metadata_matches(self,engine,expected,timeout=20):
        deadline=time.monotonic()+timeout
        while True:
            actual=self.metadata_view(engine)
            if actual==expected:return
            self.assertLess(time.monotonic(),deadline,{'expected':expected,'actual':actual})
            time.sleep(.03)

    def test_ha_metadata_settings_facets_rules_synonyms_follow_and_fresh_restore(self):
        writer=self.engine();follower=self.engine('follower',promote=False)
        self.assertEqual(self.batch(writer,[{'objectID':'one','brand':'oak','marker':'kept'}])[0],200)
        settings=self.metadata_call(writer,'PUT','settings',{'attributesForFaceting':['brand']})
        self.wait_settings_published(writer,settings['taskID'])
        self.metadata_call(writer,'PUT','rules/r1',{'objectID':'r1','consequence':{'userData':{'marker':'first'}}})
        self.metadata_call(writer,'PUT','synonyms/s1',{'objectID':'s1','type':'synonym','synonyms':['oak','tree']})
        expected=self.metadata_view(writer)
        self.assertEqual(expected['facets'],{'brand':{'oak':1}})
        self.wait_metadata_matches(follower,expected)
        fresh=self.engine('fresh',promote=False)
        self.wait_metadata_matches(fresh,expected)
        self.assert_acknowledged_documents(fresh,{'one':{'brand':'oak','marker':'kept'}})
        self.assertEqual(self.promote(follower,2)[0],200)
        self.metadata_call(follower,'POST','rules/batch?clearExistingRules=true',[{'objectID':'r2','consequence':{}}])
        self.metadata_call(follower,'POST','synonyms/batch?replaceExistingSynonyms=true',[{'objectID':'s2','type':'synonym','synonyms':['pine','tree']}])
        replaced=self.metadata_view(follower)
        self.assertEqual([rule['objectID'] for rule in replaced['rules']],['r2'])
        self.assertEqual([synonym['objectID'] for synonym in replaced['synonyms']],['s2'])
        self.wait_metadata_matches(fresh,replaced)
        self.metadata_call(follower,'DELETE','rules/r2')
        self.metadata_call(follower,'DELETE','synonyms/s2')
        self.metadata_call(follower,'PUT','rules/final',{'objectID':'final','consequence':{}})
        self.metadata_call(follower,'PUT','synonyms/final',{'objectID':'final','type':'synonym','synonyms':['end','finish']})
        self.metadata_call(follower,'POST','rules/clear',{})
        self.metadata_call(follower,'POST','synonyms/clear',{})
        expected=self.metadata_view(follower)
        code,raw,_=self.batch(writer,[{'objectID':'stale','marker':'must-refuse'}])
        if code==200:self.stop_for_safety('200 from a stale writer',{'response':raw.decode()})
        promoted_follower=self.engine('promoted-follower',promote=False)
        self.wait_metadata_matches(promoted_follower,expected)
        restored=self.engine('after-promotion',promote=False)
        self.wait_metadata_matches(restored,expected)
        self.measurements['metadata_order']={'copies_verified':4,'promotions':1,'facet_count':1,'missing_accepted_documents':0}

    def test_ha_metadata_concurrent_rule_saves_equal_follower(self):
        writer=self.engine();follower=self.engine('follower',promote=False)
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            futures=[pool.submit(self.metadata_call,writer,'PUT','rules/'+name,{'objectID':name,'consequence':{}}) for name in ['left','right']]
            for future in futures:future.result()
        expected=self.metadata_view(writer)
        self.assertEqual([r['objectID'] for r in expected['rules']],['left','right'])
        self.wait_metadata_matches(follower,expected)

    def test_ha_settings_blocked_index_does_not_block_other_settings_publication(self):
        proxy=self.proxy();writer=self.engine(proxy=proxy)
        proxy.mode='interrupt'
        first=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':7})
        deadline=time.monotonic()+10
        while not proxy.puts:
            self.assertLess(time.monotonic(),deadline,'blocked settings upload was not attempted')
            time.sleep(.02)
        second=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':9},tenant='second')
        self.wait_settings_published(writer,second['taskID'],'second')
        state=api(writer.base,f"/1/indexes/docs/task/{first['taskID']}")
        self.assertEqual(state['status'],'notPublished')
        proxy.mode='normal'
        self.wait_settings_published(writer,first['taskID'])

    def test_ha_metadata_virtual_and_primary_settings_fixed_refusal(self):
        writer=self.engine()
        before=api(writer.base,'/1/indexes/docs/settings')
        for payload in [{'replicas':['virtual(other)']},{'primary':'other'}]:
            code,raw,_=request(writer.base+'/1/indexes/docs/settings','PUT',payload)
            self.assertEqual(code,409,raw)
            self.assertEqual(json.loads(raw)['message'],'This operation is not available on a high-availability index')
        self.assertEqual(api(writer.base,'/1/indexes/docs/settings'),before)

    def wait_metadata_snapshot_ready(self, follower):
        # Pre-serve repair unloads the HA-opened index. Join its cold load,
        # then its first idle observation; both can write independently of HTTP.
        self.assertEqual(api(follower.base,'/1/indexes/docs/query','POST',
            {'query':'','hitsPerPage':0})['nbHits'],0)
        artifact=self.root/'data/docs/write_backpressure_pause.json'
        deadline=time.monotonic()+10
        while True:
            try:sample=json.loads(artifact.read_text())['observations'][-1]['sampled_at_ms']
            except FileNotFoundError:sample=None
            # Samples are at least30s apart. A fresh completed sample plus the
            # bounded10s comparison below excludes the next unrelated rewrite.
            if sample is not None and 0 <= time.time()*1000-sample < 5000:return
            self.assertLess(time.monotonic(),deadline,'first idle observation did not finish')
            time.sleep(.02)

    def test_ha_metadata_follower_and_retired_admission_creates_no_files(self):
        follower=self.engine(promote=False)
        self.wait_metadata_snapshot_ready(follower)
        comparison_deadline=time.monotonic()+10
        routes=[('PUT','settings',{'hitsPerPage':7}),('POST','settings',{'hitsPerPage':8}),
            ('PUT','rules/r',{'objectID':'r','consequence':{}}),('DELETE','rules/r',None),
            ('POST','rules/batch?clearExistingRules=true',[{'objectID':'r','consequence':{}}]),('POST','rules/clear',{}),
            ('PUT','synonyms/s',{'objectID':'s','type':'synonym','synonyms':['x','y']}),('DELETE','synonyms/s',None),
            ('POST','synonyms/batch?replaceExistingSynonyms=true',[{'objectID':'s','type':'synonym','synonyms':['x','y']}]),('POST','synonyms/clear',{})]
        def tree():
            path=self.root/'data/docs'
            return {str(p.relative_to(path)):p.read_bytes() for p in path.rglob('*') if p.is_file()} if path.exists() else {}
        for retired in [False,True]:
            if retired:self.assertEqual(self.remove_registration(follower)[0],200)
            for method,suffix,body in routes:
                before=tree()
                code,raw,_=request(follower.base+'/1/indexes/docs/'+suffix,method,body)
                self.assertNotEqual(code,200,raw)
                self.assertNotEqual(code,202,raw)
                self.assertEqual(tree(),before,(retired,method,suffix))
                self.assertLess(time.monotonic(),comparison_deadline,
                    'admission comparison exceeded its quiet observation window')
            if retired:self.assertFalse((self.root/'data/docs').exists())

    def test_ha_queued_partial_settings_merge_before_any_upload_confirmation(self):
        proxy=self.proxy()
        gate=self.root/'queued-merge-handoff'
        engine=self.engine(proxy=proxy,extra_env={'FLAPJACK_HA_TEST_SETTINGS_HANDOFF_GATE':str(gate)})
        proxy.mode='interrupt'
        try:
            first=self.metadata_call(engine,'PUT','settings',{'hitsPerPage':7})
            deadline=time.monotonic()+10
            while not gate.with_suffix('.reached').exists():
                self.assertLess(time.monotonic(),deadline,'first settings task did not reach its handoff')
                time.sleep(.01)
            second=self.metadata_call(engine,'PUT','settings',{'attributesToRetrieve':['objectID']})
            self.assertEqual(self.committed_rows(),[],'both patches must queue before the first metadata append')
        finally:gate.with_suffix('.release').write_text('continue\n')
        self.wait_for_committed_sequence(2)
        deadline=time.monotonic()+10
        while not proxy.puts:
            self.assertLess(time.monotonic(),deadline,'fixture uploader did not reach blocked storage')
            time.sleep(.01)
        self.assertTrue(proxy.puts,'fixture must have reached the blocked uploader')
        self.assertFalse(self.logs(),'neither settings row may be remotely confirmed in this specimen')
        settings=api(engine.base,'/1/indexes/docs/settings')
        self.assertEqual(settings['hitsPerPage'],7,'second queued partial settings overwrote an unrelated field')
        self.assertEqual(settings['attributesToRetrieve'],['objectID'])
        proxy.mode='normal'
        self.wait_settings_published(engine,first['taskID'])
        self.wait_settings_published(engine,second['taskID'])

    def test_ha_settings_certificate_counts_one_row_after_two_document_facet_rebuild(self):
        engine=self.engine()
        self.assertEqual(self.batch(engine,[{'objectID':str(n),'brand':'oak'} for n in range(2)])[0],200)
        settings=self.metadata_call(engine,'PUT','settings',{'attributesForFaceting':['brand']})
        self.wait_settings_published(engine,settings['taskID'],timeout=3)
        self.assertEqual(self.metadata_view(engine)['facets'],{'brand':{'oak':2}})

    def test_ha_settings_reserved_null_and_embedder_fields_are_refused(self):
        from step1_probe import request
        import json
        engine=self.engine()
        for body in [{'primary':None},{'embedders':{}},{'embedders':None}]:
            code,raw,_=request(engine.base+'/1/indexes/docs/settings','PUT',body)
            self.assertEqual(code,409,(body,raw))
            self.assertEqual(json.loads(raw)['message'],'This operation is not available on a high-availability index')

    def test_ha_stale_failed_settings_task_is_not_found(self):
        gate=self.root/'failed-settings-handoff'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_SETTINGS_HANDOFF_GATE':str(gate)})
        candidate=self.engine('candidate',promote=False)
        try:
            pending=self.metadata_call(writer,'PUT','settings',{'attributesForFaceting':['brand']})
            deadline=time.monotonic()+10
            while not gate.with_suffix('.reached').exists():
                self.assertLess(time.monotonic(),deadline,'settings task did not reach its pre-append handoff')
                time.sleep(.01)
            self.assertEqual(self.committed_rows(),[])
            path=self.root/'data/docs/settings.json'
            path.write_text('{invalid fixture settings')
        finally:gate.with_suffix('.release').write_text('continue\n')
        deadline=time.monotonic()+15
        while True:
            code,raw,_=request(writer.base+f"/1/indexes/docs/task/{pending['taskID']}")
            if code==400:
                self.assert_failed_task(code,raw)
                break
            self.assertEqual(code,200,raw)
            self.assertEqual(json.loads(raw)['status'],'notPublished')
            self.assertLess(time.monotonic(),deadline,'settings task never failed before append')
            time.sleep(.03)
        self.assertEqual(self.logs(),[],'failed task wrote a remote row')
        self.assertEqual(self.promote(candidate,2)[0],200)
        removed,raw,_=self.remove_registration(writer)
        self.assertIn(removed,(200,503),raw)
        deadline=time.monotonic()+20
        while True:
            code,raw,_=request(writer.base+'/internal/ha/status?tenant_id=docs')
            if code==404:break
            self.assertEqual(removed,503,'200 removal must already be finished')
            self.assertEqual(code,200,raw)
            self.assertLess(time.monotonic(),deadline,'owned removal did not finish after its HTTP deadline')
            time.sleep(.02)
        self.assertFalse((self.root/'data/docs').exists(),'removal completed without deleting the old generation')
        self.assertEqual(self.register(writer,self.registration_body())[0],202)
        self.wait_registered(writer)
        # The replacement registration is a follower: absence is not proof
        # that its current writer never issued this number.
        code, raw, _ = request(writer.base+f"/1/indexes/docs/task/{pending['taskID']}")
        self.assertEqual(code, 200, raw)
        self.assertEqual(json.loads(raw), {'status': 'notPublished', 'pendingTask': True})
        self.assertEqual(request(writer.base+f"/1/task/{pending['taskID']}")[0], 404)
        # An admitted writer can prove the failed, unnumbered task is absent.
        self.assertEqual(self.promote(writer, 3)[0], 200)
        for suffix in [f"/1/indexes/docs/task/{pending['taskID']}", f"/1/task/{pending['taskID']}"]:
            self.assertEqual(request(writer.base+suffix)[0], 404)

    def test_ha_queued_settings_cannot_borrow_replacement_generation_at_handoff(self):
        gate=self.root/'settings-handoff'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_SETTINGS_HANDOFF_GATE':str(gate)})
        candidate=self.engine('candidate',promote=False)
        old=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':7})
        deadline=time.monotonic()+10
        try:
            while not gate.with_suffix('.reached').exists():
                self.assertLess(time.monotonic(),deadline,'settings handoff checkpoint not reached')
                time.sleep(.02)
            self.assertEqual(self.promote(candidate,2)[0],200)
            self.assertEqual(self.remove_registration(writer)[0],200)
            new_identity=self.identities['docs']+'-replacement'
            self.assertEqual(self.register(writer,self.registration_body(identity=new_identity))[0],202)
            self.wait_registered(writer)
            self.assertEqual(self.promote(writer,1)[0],200)
        finally:gate.with_suffix('.release').write_text('continue\n')
        # This task is behind the old settings future on the same global worker.
        barrier=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':9},tenant='second')
        self.wait_settings_published(writer,barrier['taskID'],'second')
        self.assertEqual(api(writer.base,'/1/indexes/docs/settings')['hitsPerPage'],20,
                         'old queued work mutated the replacement identity')
        code,raw,_=request(writer.base+f"/1/indexes/docs/task/{old['taskID']}")
        self.assertEqual(code,404,raw)
        self.identities['docs']=new_identity
        self.assertEqual(self.logs(),[],'old queued work entered the new identity log')

    def test_ha_document_flush_failure_does_not_strand_other_index_settings(self):
        if os.name != 'posix':self.skipTest('native writer-lock proof requires POSIX flock')
        import fcntl
        gate=self.root/'metadata-flush'
        document_gate=self.root/'document-received'
        completion_gate=self.root/'settings-completion'
        # This pins the one-stage admission journal and pre-flush seam.
        # The pipeline counterpart is pipeline_settings_after_apply_failure.
        engine=self.engine(extra_env={'FLAPJACK_HA_PIPELINE':'0','FLAPJACK_WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_MS':'2000','FLAPJACK_HA_TEST_DOCUMENT_GATE':str(document_gate),'FLAPJACK_HA_TEST_SETTINGS_COMPLETION_GATE':str(completion_gate),'FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'100000','FLAPJACK_HA_ACK_TIMEOUT_MS':'15000','FLAPJACK_HA_TEST_METADATA_FLUSH_GATE':str(gate)})
        with (self.root/'data/docs/.tantivy-writer.lock').open('a') as lock:
            fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                document=pool.submit(self.batch,engine,[{'objectID':'blocked','marker':'unacknowledged'}])
                deadline=time.monotonic()+3
                while not list((self.root/'data/docs/write_admission').glob('*.json')):
                    self.assertLess(time.monotonic(),deadline,'document admission was not journaled before metadata')
                    time.sleep(.01)
                deadline=time.monotonic()+10
                while not document_gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(),deadline,'worker did not receive document')
                    time.sleep(.01)
                first=self.metadata_call(engine,'PUT','settings',{'hitsPerPage':7})
                deadline=time.monotonic()+10
                try:
                    while not completion_gate.with_suffix('.reached').exists():
                        self.assertLess(time.monotonic(),deadline,'metadata was not queued')
                        time.sleep(.01)
                    document_gate.with_suffix('.release').write_text('continue\n')
                    completion_gate.with_suffix('.release').write_text('continue\n')
                    while not gate.with_suffix('.reached').exists():
                        self.assertLess(time.monotonic(),deadline,'metadata never reached the exact pre-flush boundary')
                        time.sleep(.01)
                    self.assertEqual(gate.with_suffix('.reached').read_text(),'1','fixture must have exactly one prior pending document')
                    second=self.metadata_call(engine,'PUT','settings',{'hitsPerPage':9},tenant='second')
                finally:
                    gate.with_suffix('.release').write_text('continue\n')
                    document_gate.with_suffix('.release').write_text('continue\n')
                    completion_gate.with_suffix('.release').write_text('continue\n')
                self.wait_settings_published(engine,second['taskID'],'second',timeout=10)
                code,raw,_=document.result(timeout=10)
                self.assertEqual(code,503,raw)
                code,raw,_=request(engine.base+f"/1/indexes/docs/task/{first['taskID']}")
                self.assert_failed_task(code,raw)
                self.assertEqual(self.logs(),[],'failed local work must not publish rows while the native lock is held')
        self.assertFalse(any(row['op_type']=='settings' for obj in self.logs() for row in obj['entries']),
                         'the failed settings task must not log a row even after the lock is released')
        self.assertEqual(self.metadata_view(engine)['settings']['hitsPerPage'],20)

    def test_ha_metadata_snapshot_then_tail_restores_every_resource(self):
        writer=self.engine()
        self.assertEqual(self.batch(writer,[{'objectID':'one','brand':'oak','marker':'before-snapshot'}])[0],200)
        task=self.metadata_call(writer,'PUT','settings',{'attributesForFaceting':['brand']})
        self.wait_settings_published(writer,task['taskID'])
        self.metadata_call(writer,'PUT','rules/before',{'objectID':'before','consequence':{}})
        self.metadata_call(writer,'PUT','synonyms/before',{'objectID':'before','type':'synonym','synonyms':['oak','tree']})
        code,raw,_=request(writer.base+'/1/indexes/docs/snapshot','POST',{})
        self.assertEqual(code,200,raw)
        self.assertEqual(self.batch(writer,[{'objectID':'two','brand':'pine','marker':'after-snapshot'}])[0],200)
        task=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':7})
        self.wait_settings_published(writer,task['taskID'])
        self.metadata_call(writer,'PUT','rules/after',{'objectID':'after','consequence':{}})
        self.metadata_call(writer,'PUT','synonyms/after',{'objectID':'after','type':'synonym','synonyms':['pine','tree']})
        expected=self.metadata_view(writer)
        self.assertEqual(expected['settings']['hitsPerPage'],7)
        self.assertEqual(expected['facets'],{'brand':{'oak':1,'pine':1}})
        restored=self.engine('snapshot-restored',promote=False)
        self.wait_metadata_matches(restored,expected)
        self.assert_acknowledged_documents(restored,{'one':{'marker':'before-snapshot'},'two':{'marker':'after-snapshot'}})
        writer.close()
        restarted=self.engine()
        self.wait_metadata_matches(restarted,expected)
        self.measurements['metadata_snapshot']={'documents':2,'rules':2,'synonyms':2,'snapshot_and_tail':True,'same_disk_restart':True}

    def test_ha_worker_exit_before_queued_metadata_does_not_block_other_index(self):
        if os.name != 'posix':self.skipTest('native writer-lock proof requires POSIX flock')
        import fcntl
        gate=self.root/'settings-completion'
        document_gate=self.root/'document-received'
        upload_hold=self.root/'hold-worker-exit-upload'
        upload_hold.touch()
        engine=self.engine(extra_env={'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE':str(upload_hold),'FLAPJACK_WRITE_QUEUE_WRITER_ACQUIRE_TIMEOUT_MS':'2000','FLAPJACK_HA_TEST_DOCUMENT_GATE':str(document_gate),'FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1','FLAPJACK_HA_ACK_TIMEOUT_MS':'15000','FLAPJACK_HA_TEST_SETTINGS_COMPLETION_GATE':str(gate)})
        with (self.root/'data/docs/.tantivy-writer.lock').open('a') as lock:
            fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                document=pool.submit(self.batch,engine,[{'objectID':'blocked','marker':'unacknowledged'}])
                deadline=time.monotonic()+3
                if not engine.ha_pipeline_for_tests:
                    while not list((self.root/'data/docs/write_admission').glob('*.json')):
                        self.assertLess(time.monotonic(),deadline,'document was not admitted before settings')
                        time.sleep(.01)
                deadline=time.monotonic()+10
                while not document_gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(),deadline,'worker did not receive document')
                    time.sleep(.01)
                if engine.ha_pipeline_for_tests:
                    self.assertEqual(list((self.root/'data/docs/write_admission').glob('*.json')),[],
                                     'pipeline document admission must not retain a replay request')
                first=self.metadata_call(engine,'PUT','settings',{'hitsPerPage':7})
                try:
                    deadline=time.monotonic()+10
                    while not gate.with_suffix('.reached').exists():
                        self.assertLess(time.monotonic(),deadline,'settings were not queued before worker exit')
                        time.sleep(.01)
                    document_gate.with_suffix('.release').write_text('continue\n')
                    code,raw,_=document.result(timeout=10)
                    self.assertEqual(code,503,raw)
                finally:
                    document_gate.with_suffix('.release').write_text('continue\n')
                    gate.with_suffix('.release').write_text('continue\n')
                upload_hold.unlink()  # The failed docs generation cannot upload; let second work.
                second=self.metadata_call(engine,'PUT','settings',{'hitsPerPage':9},tenant='second')
                self.wait_settings_published(engine,second['taskID'],'second',timeout=10)
                self.assertEqual(api(engine.base,'/1/indexes/second/settings')['hitsPerPage'],9)
                code,raw,_=request(engine.base+f"/1/indexes/docs/task/{first['taskID']}")
                self.assert_failed_task(code,raw)
                self.assertEqual(self.logs(),[],'queued failed metadata must not append a row')
        if engine.ha_pipeline_for_tests:
            code,raw,headers=request(engine.base+'/1/indexes/docs/settings')
            self.assertEqual(code,503,raw)
            self.assertIn('retry-after',{key.lower():value for key,value in headers.items()})
            self.assertEqual(self.status(engine)['state'],'needs_rebuild')
            self.assertEqual(self.batch(engine,[{'objectID':'held-must-refuse'}])[0],503)
            # Numbered work cannot be retracted or healed in place. Reopen its
            # retained tail before the original retry/publication assertions.
            engine.process.kill();engine.process.wait()
            engine=self.engine()
        self.assertEqual(api(engine.base,'/1/indexes/docs/settings')['hitsPerPage'],20)
        code,raw,_=self.batch(engine,[{'objectID':'retry','marker':'accepted'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(engine,json.loads(raw)['taskID'])
        self.assertFalse(any(row['op_type']=='settings' for obj in self.logs() for row in obj['entries']))
        self.restore_equals_primary(engine)
