"""Follower, promotion, floor and crash recovery through the HTTP API."""
import hashlib
import json
import time
from step1_probe import api, request


class ProtocolCases:
    def test_fresh_restore_retries_read_errors_at_same_applied_position(self):
        writer=self.engine()
        self.assertEqual(self.batch(writer,[{'objectID':'same','marker':'snapshot'}])[0],200)
        api(writer.base,'/1/indexes/docs/snapshot','POST',{})
        self.assertEqual(self.batch(writer,[{'objectID':'same','marker':'tail'}])[0],200)
        writer.close()
        proxy=self.proxy();attempts=[]
        def before_get(path):
            if path.endswith(f'{4:020}'):
                attempts.append(path)
                proxy.read_error=len(attempts)<=2
        proxy.before_log_get=before_get
        fresh=self.engine('read-retry',proxy=proxy,promote=False)
        self.assertGreaterEqual(len(attempts),3)
        self.assertEqual(self.status(fresh)['source_seq'],2)
        self.assertEqual(self.status(fresh)['role'],'follower')
        self.assert_acknowledged_documents(fresh,{'same':{'marker':'tail'}})
        self.assertEqual(self.batch(fresh,[{'objectID':'refused'}])[0],503)

    def test_fresh_restore_persistent_read_error_never_publishes_partial_index(self):
        writer=self.engine()
        self.assertEqual(self.batch(writer,[{'objectID':'accepted','marker':'kept'}])[0],200)
        writer.close()
        proxy=self.proxy();attempts=[]
        def before_get(path):
            proxy.read_error=path.endswith(f'{3:020}')
            if proxy.read_error:attempts.append(path)
        proxy.before_log_get=before_get
        with self.assertRaises(RuntimeError):
            self.engine('read-unavailable',proxy=proxy,promote=False)
        self.assertEqual(len(attempts),3)
        self.assertFalse((self.root/'read-unavailable/docs').exists())

    def status(self, engine):
        return api(engine.base, '/internal/ha/status?tenant_id=docs')

    def promote(self, engine, number):
        return request(engine.base+'/internal/ha/promote','POST',
                       {'tenant_id':'docs','promotion_number':number},timeout=180)

    def wait_document(self, engine, object_id, expected, timeout=20):
        deadline=time.monotonic()+timeout
        while time.monotonic()<deadline:
            status,body,_=request(engine.base+'/1/indexes/docs/'+object_id)
            if status==200 and all(json.loads(body).get(k)==v for k,v in expected.items()):
                return
            time.sleep(.02)
        self.fail('follower did not apply '+object_id)

    def test_fresh_engine_is_follower_and_refuses_before_admission(self):
        engine=self.engine(promote=False)
        status,body,headers=self.batch(engine,[{'objectID':'refused','marker':'not-admitted'}])
        self.assertEqual(status,503,body)
        self.assertEqual({k.lower():v for k,v in headers.items()}.get('x-flapjack-write-ambiguous'),'false')
        state=self.status(engine)
        self.assertEqual(state['role'],'follower')
        self.assertEqual(state['promotion_number'],0)
        self.assertEqual(state['last_applied_slot'],0)
        self.assertEqual(self.logs(),[])
        self.assertEqual(api(engine.base,'/1/indexes/docs/query','POST',{'query':'','hitsPerPage':0})['nbHits'],0)

    def test_first_intent_is_permanent_and_own_intent_is_idempotent(self):
        engine=self.engine(promote=False)
        status,body,_=self.promote(engine,1)
        self.assertEqual(status,200,body)
        self.assertEqual(self.promote(engine,0)[0],400)
        state=self.status(engine)
        self.assertEqual((state['role'],state['promotion_number'],state['last_applied_slot']),('writer',1,1))
        key=f"log/{self.identities['docs']}/{1:020}"
        status,raw,_=self.remote(key)
        self.assertEqual(status,200)
        takeover=json.loads(raw)
        self.assertEqual(takeover['record_type'],'takeover')
        self.assertEqual(takeover['entries'],[])
        self.assertEqual(takeover['digest'],hashlib.sha256(b'[]').hexdigest())
        self.assertEqual(takeover['promotion_number'],1)
        self.assertEqual(takeover['previous_hash'],'')
        own=self.status(engine)['own_writer_id']
        engine.process.kill();engine.process.wait()
        engine=self.engine(promote=False)
        self.assertEqual((self.status(engine)['role'],self.status(engine)['own_writer_id'],self.status(engine)['source_seq']),('writer',own,0))
        self.assertEqual(self.remote(key)[1],raw)
        self.assertEqual(self.batch(engine,[{'objectID':'first','marker':'accepted'}])[0],200)
        self.assertEqual(self.promote(engine,1)[0],200)
        self.assertEqual(self.remote(key)[1],raw)
        self.assertEqual(self.remote(key[:-20]+f'{3:020}')[0],404)
        _,body,_=self.remote(key[:-20]+f'{2:020}')
        batch=json.loads(body)
        self.assertEqual(batch['promotion_number'],1)
        self.assertEqual(batch['writer_id'],takeover['writer_id'])
        self.assertEqual(batch['entries'][0]['seq'],1)
        self.assertEqual(batch['previous_hash'],hashlib.sha256(raw).hexdigest())
        candidate=self.engine('candidate',promote=False)
        self.assertEqual(self.promote(candidate,1)[0],409)
        self.assertEqual(self.batch(candidate,[{'objectID':'stale','marker':'refused'}])[0],503)

    def test_follower_tails_search_and_refuses_its_own_writes(self):
        writer=self.engine()
        follower=self.engine('follower',promote=False)
        docs=[{'objectID':f'follow-{i}','marker':str(i)} for i in range(20)]
        for doc in docs:
            self.assertEqual(self.batch(writer,[doc])[0],200)
        for doc in docs:
            self.wait_document(follower,doc['objectID'],doc)
        state=self.status(follower)
        self.assertEqual(state['role'],'follower')
        self.assertEqual(state['promotion_number'],1)
        self.assertGreaterEqual(state['last_applied_slot'],2)
        self.assertIsInstance(state['last_applied_age_ms'],int)
        self.assertEqual(self.batch(follower,[{'objectID':'forbidden'}])[0],503)
        self.assert_acknowledged_documents(writer,{d['objectID']:d for d in docs})
        self.assert_acknowledged_documents(follower,{d['objectID']:d for d in docs})

    def test_each_role_and_own_writer_identity_survives_restart(self):
        writer=self.engine()
        own=self.status(writer)['own_writer_id']
        code,raw,_=self.batch(writer,[{'objectID':'before','marker':'accepted'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        follower=self.engine('follower',promote=False)
        self.wait_document(follower,'before',{'marker':'accepted'})
        follower_state=self.status(follower)
        follower.process.kill();follower.process.wait()
        resumed=self.engine('follower',promote=False)
        state=self.status(resumed)
        self.assertEqual(state['role'],'follower')
        self.assertEqual(state['promotion_number'],1)
        self.assertEqual(state['own_writer_id'],follower_state['own_writer_id'])
        self.assertEqual(self.batch(resumed,[{'objectID':'refused'}])[0],503)
        writer.process.kill();writer.process.wait()
        resumed_writer=self.engine(promote=False)
        state=self.status(resumed_writer)
        self.assertEqual((state['role'],state['promotion_number'],state['own_writer_id']),('writer',1,own))
        code,raw,_=self.batch(resumed_writer,[{'objectID':'after','marker':'accepted'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(resumed_writer,json.loads(raw)['taskID'])
        self.assert_acknowledged_documents(resumed_writer,{'before':{'marker':'accepted'},'after':{'marker':'accepted'}})

    def test_follower_snapshot_is_at_a_whole_applied_object(self):
        writer=self.engine()
        docs=[{'objectID':f'snapshot-{i}','marker':str(i)} for i in range(40)]
        self.assertEqual(self.batch(writer,docs)[0],200)
        follower=self.engine('follower',promote=False)
        self.wait_document(follower,docs[-1]['objectID'],docs[-1])
        snapshot=api(follower.base,'/1/indexes/docs/snapshot','POST',{})
        state=self.status(follower)
        self.assertEqual(state['role'],'follower')
        self.assertEqual(snapshot['source_seq'],40)
        self.assertEqual(snapshot['log_number'],state['last_applied_slot'])
        self.assertEqual(self.batch(writer,[{'objectID':'tail','marker':'accepted'}])[0],200)
        writer.process.kill();writer.process.wait()
        restored=self.engine('restored',promote=False)
        self.assert_acknowledged_documents(restored,{d['objectID']:d for d in docs}|{'tail':{'marker':'accepted'}})

    def test_scheduled_follower_snapshot_keeps_primary_writable(self):
        writer=self.engine()
        self.assertEqual(self.batch(writer,[{'objectID':'scheduled','marker':'accepted'}])[0],200)
        follower=self.engine('scheduled-follower',promote=False,
            extra_env={'FLAPJACK_SNAPSHOT_INTERVAL':'1', 'FLAPJACK_HA_SNAPSHOT_MAX_AGE_SECS':'1'})
        deadline=time.monotonic()+20
        notes=[]
        while time.monotonic()<deadline:
            import urllib.parse, xml.etree.ElementTree as ET
            status,raw,_=self.store.request('/'+self.bucket+'/?list-type=2&prefix='+urllib.parse.quote(self.prefix+'/snapshots/',safe=''))
            self.assertEqual(status,200,raw)
            notes=[node.text for node in ET.fromstring(raw).findall('{*}Contents/{*}Key') if node.text.endswith('.json')]
            if notes:break
            self.assertEqual(self.batch(writer,[{'objectID':'during-scheduled','marker':'accepted'}])[0],200)
            time.sleep(.1)
        self.assertTrue(notes,'configured follower did not publish a scheduled snapshot')
        self.assertEqual(self.status(follower)['role'],'follower')
        self.assertEqual(self.status(writer)['role'],'writer')
        writer.process.kill();writer.process.wait()
        fresh=self.engine('scheduled-restored',promote=False)
        self.assert_acknowledged_documents(fresh,{'scheduled':{'marker':'accepted'},
                                                'during-scheduled':{'marker':'accepted'}})

    def test_takeover_can_be_first_and_restore_does_not_advance_source(self):
        obj={'format':1,'record_type':'takeover','index_identity':self.identities['docs'],
             'tenant_id':'docs','slot':1,'batch_id':'fixture-intent-one',
             'digest':hashlib.sha256(b'[]').hexdigest(),'promotion_number':1,
             'writer_id':'fixture-previous-writer','previous_hash':'','entries':[]}
        wire=json.dumps(obj,separators=(',',':')).encode()
        key=f"log/{self.identities['docs']}/{1:020}"
        self.assertEqual(self.remote(key,'PUT',wire,{'If-None-Match':'*'})[0],200)
        engine=self.engine(promote=False)
        state=self.status(engine)
        self.assertEqual((state['role'],state['promotion_number'],state['last_applied_slot'],state['source_seq']),('follower',1,1,0))
        own=state['own_writer_id']
        engine.process.kill();engine.process.wait()
        engine=self.engine(promote=False)
        self.assertEqual(self.status(engine)['own_writer_id'],own)
        self.assertEqual(self.status(engine)['role'],'follower')
        self.assertEqual(self.promote(engine,1)[0],409)
        self.assertEqual(self.promote(engine,2)[0],200)
        self.assertEqual(self.status(engine)['source_seq'],0)
        self.assertEqual(self.batch(engine,[{'objectID':'after','marker':'accepted'}])[0],200)
        _,body,_=self.remote(key[:-20]+f'{3:020}')
        self.assertEqual(json.loads(body)['entries'][0]['seq'],1)

    def test_missing_slot_with_higher_number_refuses_promotion(self):
        engine=self.engine(promote=False)
        foreign={'format':1,'record_type':'takeover','index_identity':self.identities['docs'],
                 'tenant_id':'docs','slot':2,'batch_id':'hole-fixture',
                 'digest':hashlib.sha256(b'[]').hexdigest(),'promotion_number':2,
                 'writer_id':'foreign','previous_hash':'missing-one','entries':[]}
        key=f"log/{self.identities['docs']}/{2:020}"
        self.assertEqual(self.remote(key,'PUT',json.dumps(foreign).encode(),{'If-None-Match':'*'})[0],200)
        status,body,_=self.promote(engine,1)
        self.assertEqual(status,409,body)
        self.assertEqual(self.remote(key[:-20]+f'{1:020}')[0],404)
        self.assertEqual(self.batch(engine,[{'objectID':'refused'}])[0],503)
        state=self.status(engine)
        self.assertEqual(state['role'],'follower')
        self.assertGreater(state['s3']['list_requests'],0)

    def publish_positive_floor(self, snapshot, floor):
        # Local-only protocol fixture: write a matching embedded checkpoint and
        # digest-bound note. Never remove the permanent takeover at slot 1.
        import io, tarfile, uuid
        if self.store.real_s3:self.skipTest('hand-written floor fixture is local only')
        key=snapshot['key']
        status,raw,_=self.remote(key)
        self.assertEqual(status,200)
        target=io.BytesIO()
        with tarfile.open(fileobj=io.BytesIO(raw),mode='r:gz') as source, tarfile.open(fileobj=target,mode='w:gz') as dest:
            embedded=None
            for info in source:
                file=source.extractfile(info) if info.isfile() else None
                if info.name.removeprefix('./')=='ha-snapshot.json':
                    embedded=json.loads(file.read());embedded['floor']=floor
                    content=json.dumps(embedded,separators=(',',':')).encode()
                    info.size=len(content);file=io.BytesIO(content)
                dest.addfile(info,file)
        self.assertIsNotNone(embedded)
        fixture=f"snapshots/{self.identities['docs']}/{embedded['cursor']['slot']:020}-9999999999999999999-{uuid.uuid4().hex}.tar.gz"
        archive=target.getvalue()
        note={**embedded,'snapshot_key':fixture,'snapshot_sha256':hashlib.sha256(archive).hexdigest()}
        self.assertEqual(self.remote(fixture,'PUT',archive,{'If-None-Match':'*'})[0],200)
        self.assertEqual(self.remote(fixture+'.json','PUT',json.dumps(note).encode(),{'If-None-Match':'*'})[0],200)
        return note

    def test_restore_accepts_positive_floor_and_missing_covered_batch(self):
        writer=self.engine()
        docs=[{'objectID':f'floor-{n}','marker':str(n)} for n in range(4)]
        code,raw,_=self.batch(writer,docs)
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        snapshot=api(writer.base,'/1/indexes/docs/snapshot','POST',{})
        writer.process.kill();writer.process.wait()
        note=self.publish_positive_floor(snapshot,snapshot['log_number'])
        for slot in range(2,note['floor']+1):
            key=f"log/{self.identities['docs']}/{slot:020}"
            status,raw,_=self.remote(key)
            self.assertEqual(status,200)
            self.assertEqual(json.loads(raw)['record_type'],'batch')
            self.assertIn(self.remote(key,'DELETE')[0],(200,204))
        follower=self.engine('positive-floor',promote=False)
        self.assert_acknowledged_documents(follower,{d['objectID']:d for d in docs})
        state=self.status(follower)
        self.assertEqual(state['last_applied_slot'],note['cursor']['slot'])
        self.assertEqual(state['role'],'follower')
        self.assertEqual(self.remote(f"log/{self.identities['docs']}/{1:020}")[0],200)
        follower.process.kill();follower.process.wait()
        resumed=self.engine('positive-floor',promote=False)
        self.assert_acknowledged_documents(resumed,{d['objectID']:d for d in docs})
        self.assertEqual(self.promote(resumed,2)[0],200)
        code,raw,_=self.batch(resumed,[{'objectID':'tail','marker':'accepted'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(resumed,json.loads(raw)['taskID'])
        fresh=self.engine('floor-fresh',promote=False)
        self.assert_acknowledged_documents(fresh,{d['objectID']:d for d in docs}|{'tail':{'marker':'accepted'}})

    def test_promotion_taken_slot_cases(self):
        import uuid
        for occupant in ('batch','older-takeover','newer-takeover'):
            # Distinct immutable index namespace for each scenario.
            self.prefix += '/'+occupant
            writer=self.engine('writer-'+occupant)
            self.assertEqual(self.batch(writer,[{'objectID':'before','marker':'accepted'}])[0],200)
            writer.process.kill();writer.process.wait()
            prior=self.logs()[-1]
            proxy=self.proxy()
            candidate=self.engine('candidate-'+occupant,proxy=proxy,promote=False)
            def occupy(path,wire):
                pending=json.loads(wire)
                if pending['record_type']!='takeover' or pending['promotion_number']!=3:return
                proxy.before_log_put=None
                obj={**pending,'batch_id':str(uuid.uuid4()),'writer_id':prior['writer_id']}
                if occupant=='batch':
                    row={**prior['entries'][-1],'seq':prior['entries'][-1]['seq']+1,
                         'payload':{'objectID':'raced','body':{'_id':'raced','marker':'old-writer'}}}
                    obj.update(record_type='batch',promotion_number=1,entries=[row])
                else:
                    obj.update(promotion_number=2 if occupant=='older-takeover' else 4,entries=[])
                obj['digest']=hashlib.sha256(json.dumps(obj['entries'],separators=(',',':')).encode()).hexdigest()
                key=f"log/{self.identities['docs']}/{obj['slot']:020}"
                self.assertEqual(self.remote(key,'PUT',json.dumps(obj,separators=(',',':')).encode(),{'If-None-Match':'*'})[0],200)
            proxy.before_log_put=occupy
            status,body,_=self.promote(candidate,3)
            self.assertEqual(status,409 if occupant=='newer-takeover' else 200,body)
            state=self.status(candidate)
            if occupant=='newer-takeover':
                self.assertFalse(state['writable'])
                self.assertEqual(self.batch(candidate,[{'objectID':'forbidden'}])[0],503)
                self.assertEqual(state['promotion_number'],4)
            else:
                self.assertEqual(state['promotion_number'],3)
                self.assertEqual(state['last_applied_slot'],4)
                self.assert_acknowledged_documents(candidate,{'before':{'marker':'accepted'}})
                if occupant=='batch':self.wait_document(candidate,'raced',{'marker':'old-writer'})
                self.assertEqual(self.batch(candidate,[{'objectID':'after','marker':'new-writer'}])[0],200)
            candidate.close();proxy.close()

    def test_two_promoters_converge_to_the_newer_intent(self):
        import concurrent.futures, threading
        writer=self.engine()
        writer.process.kill();writer.process.wait()
        proxies=[self.proxy(),self.proxy()]
        candidates=[self.engine('candidate-'+str(n),proxy=p,promote=False) for n,p in zip((2,3),proxies)]
        barrier=threading.Barrier(2)
        for proxy in proxies:
            def synchronize(path,wire,p=proxy):
                obj=json.loads(wire)
                if obj['record_type']=='takeover':
                    p.before_log_put=None
                    barrier.wait(timeout=15)
            proxy.before_log_put=synchronize
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            futures=[pool.submit(self.promote,e,n) for e,n in zip(candidates,(2,3))]
            results=[f.result() for f in futures]
        self.assertIn(results[0][0],(200,409))
        self.assertEqual(results[1][0],200,results[1][1])
        self.assertEqual(self.batch(candidates[1],[{'objectID':'newer','marker':'accepted'}])[0],200)
        status,body,_=self.batch(candidates[0],[{'objectID':'older','marker':'never-accepted'}])
        if status==200:self.stop_for_safety('200 from stale writer',{'status':status,'body':body.decode()})
        self.assertEqual(status,503,body)
        self.assertEqual(self.batch(candidates[0],[{'objectID':'older-again'}])[0],503)
        objects=self.logs(include_takeovers=True)
        newest=next(o for o in objects if o['record_type']=='takeover' and o['promotion_number']==3)
        self.assertTrue(all(o['promotion_number']==3 for o in objects if o['slot']>newest['slot']))
        writer_ids={o['writer_id'] for o in objects if o['record_type']=='batch'}
        self.assertEqual(writer_ids,{newest['writer_id']})

    def test_follower_killed_mid_object_reopens_and_finishes_remaining_rows(self):
        from pathlib import Path
        hold=self.root/'hold-uploader'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE':str(hold)})
        self.assertEqual(self.batch(writer,[{'objectID':'repeated','marker':'v0'},{'objectID':'accepted','marker':'survives'}])[0],200)
        cursor=json.loads((self.root/'data/docs/ha-log-state.json').read_text())['cursor']
        pause=cursor['source_seq']+1
        follower=self.engine('mid-apply',promote=False,extra_env={'FLAPJACK_HA_TEST_PAUSE_AFTER_REPLAY_SEQ':str(pause)})
        hold.write_text('hold before backlog read\n')
        for value in ('v1','v2'):
            status,body,_=self.batch(writer,[{'objectID':'repeated','marker':value}])
            self.assertEqual(status,503,body)
        hold.unlink()
        deadline=time.monotonic()+30
        while f'HA replay paused after committed source sequence {pause}' not in Path(follower.log.name).read_text():
            self.assertLess(time.monotonic(),deadline,'mid-object fault seam was not reached')
            time.sleep(.02)
        state=json.loads((self.root/'mid-apply/docs/ha-log-state.json').read_text())
        self.assertEqual(state['cursor'],cursor,'applier advanced cursor in the middle of an object')
        follower.process.kill();follower.process.wait()
        resumed=self.engine('mid-apply',promote=False)
        self.assertEqual(self.status(resumed)['role'],'follower')
        self.assertEqual(api(resumed.base,'/1/indexes/docs/repeated')['marker'],'v2')
        self.assert_acknowledged_documents(resumed,{'accepted':{'marker':'survives'}})
        batches=self.logs()
        self.assertEqual(len(batches[-1]['entries']),2,'fixture must put repeated IDs in ONE immutable object')
        self.assertEqual(self.status(resumed)['source_seq'],cursor['source_seq']+2)

    def test_follower_missing_below_floor_marks_then_restores_on_restart(self):
        import threading
        if self.store.real_s3:self.skipTest('local floor fixture only')
        writer=self.engine()
        proxy=self.proxy()
        follower=self.engine('floor-follower',proxy=proxy,promote=False)
        entered,release=threading.Event(),threading.Event()
        def hold(path):
            if path.endswith(f'{2:020}'):
                proxy.before_log_get=None
                entered.set()
                if not release.wait(30):raise RuntimeError('floor fixture did not release GET')
        proxy.before_log_get=hold
        try:
            self.assertTrue(entered.wait(10),'follower poll did not reach missing slot')
            self.assertEqual(self.batch(writer,[{'objectID':'covered','marker':'accepted'}])[0],200)
            snapshot=api(writer.base,'/1/indexes/docs/snapshot','POST',{})
            self.assertEqual(snapshot['log_number'],2)
            self.publish_positive_floor(snapshot,2)
            self.assertIn(self.remote(f"log/{self.identities['docs']}/{2:020}",'DELETE')[0],(200,204))
        finally:release.set()
        marker=self.root/'floor-follower'/'.ha-rebuild-docs.json'
        # Cheap waiting misses deliberately defer floor metadata to the next
        # once-per-minute full check. Include its idle poll and I/O margin.
        deadline=time.monotonic()+75
        while not marker.exists():
            self.assertLess(time.monotonic(),deadline,'follower treated a covered missing slot as end')
            time.sleep(.02)
        self.assertTrue((self.root/'floor-follower/docs').exists(),'follower performed a live wipe')
        self.assertIsNone(self.status(follower)['end_confirmed_at_ms'])
        self.assertEqual(self.promote(follower,2)[0],409)
        follower.process.kill();follower.process.wait()
        resumed=self.engine('floor-follower',promote=False)
        self.assert_acknowledged_documents(resumed,{'covered':{'marker':'accepted'}})
        self.assertEqual(self.status(resumed)['role'],'follower')
        self.assertFalse(marker.exists())
        self.assertTrue(list((self.root/'.floor-follower-ha-quarantine').glob('docs-*')))
        self.assertEqual(self.promote(resumed,2)[0],200)
        self.assertEqual(self.batch(resumed,[{'objectID':'after','marker':'accepted'}])[0],200)

    def test_pending_takeover_restart_resends_same_wire_and_slot_after_404(self):
        proxy=self.proxy()
        engine=self.engine(proxy=proxy,promote=False,io_timeout=500)
        proxy.takeover_mode='interrupt'
        def fail_pending_reads(path,wire):
            if json.loads(wire)['record_type']=='takeover':
                proxy.before_log_put=None
                proxy.read_error=True
        proxy.before_log_put=fail_pending_reads
        status,body,headers=self.promote(engine,1)
        self.assertEqual(status,503,body)
        self.assertNotIn('x-flapjack-write-ambiguous',{key.lower():value for key,value in headers.items()})
        journal=json.loads((self.root/'data/docs/ha-log-state.json').read_text())
        wire=journal['pending_wire'].encode()
        pending=json.loads(wire)
        self.assertEqual((pending['record_type'],pending['slot']),('takeover',1))
        self.assertEqual(self.batch(engine,[{'objectID':'not-admitted'}])[0],503)
        attempts=len(proxy.takeovers)
        time.sleep(2.2)
        self.assertEqual(len(proxy.takeovers),attempts,'failed GET authorized resend')
        engine.process.kill();engine.process.wait()
        proxy.takeover_mode='normal';proxy.read_error=False
        resumed=self.engine(proxy=proxy,promote=False)
        state=self.status(resumed)
        self.assertEqual((state['role'],state['promotion_number'],state['own_writer_id']),('writer',1,journal['own_writer_id']))
        self.assertGreaterEqual(len(proxy.takeovers),2)
        self.assertTrue(all(attempt['body']==wire and attempt['conditional']=='*' and attempt['journal_matches'] for attempt in proxy.takeovers))
        self.assertEqual(len({attempt['path'] for attempt in proxy.takeovers}),1)
        self.assertEqual(self.logs(include_takeovers=True),[pending])
        code,raw,_=self.batch(resumed,[{'objectID':'after','marker':'accepted'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(resumed,json.loads(raw)['taskID'])
        self.restore_equals_primary(resumed)

    def test_takeover_uncertain_replies_settle_own_slot_before_writer_admission(self):
        for mode in ('precondition_reply','drop_reply','timeout_reply'):
            self.prefix+='/'+mode
            proxy=self.proxy()
            engine=self.engine(mode,proxy=proxy,promote=False,io_timeout=500)
            proxy.takeover_mode=mode
            started=time.monotonic()
            status,body,_=self.promote(engine,1)
            confirmed=time.monotonic()
            self.assertEqual(status,200,body)
            attempt=proxy.takeovers[0]
            self.assertTrue(any(row['path']==attempt['path'] and started<=row['time']<confirmed for row in proxy.reads),'uncertain takeover confirmed without GET')
            self.assertEqual(len(self.logs(include_takeovers=True)),1)
            self.assertTrue(all(row['body']==attempt['body'] and row['path']==attempt['path'] for row in proxy.takeovers))
            self.assertEqual(self.batch(engine,[{'objectID':'confirmed','marker':mode}])[0],200)
            engine.close();proxy.close()

    def test_follower_snapshot_waits_for_whole_object_without_fencing_primary(self):
        import concurrent.futures,threading
        hold=self.root/'snapshot-hold-uploader'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE':str(hold)})
        self.assertEqual(self.batch(writer,[{'objectID':'same','marker':'v0'},{'objectID':'accepted','marker':'before'}])[0],200)
        proxy=self.proxy()
        follower=self.engine('snapshot-follower',proxy=proxy,promote=False,io_timeout=60000)
        entered,release=threading.Event(),threading.Event()
        def before_get(path):
            if path.endswith(f'{3:020}'):
                proxy.before_log_get=None
                entered.set()
                if not release.wait(60):raise RuntimeError('whole-object fixture did not release GET')
        proxy.before_log_get=before_get
        try:
            self.assertTrue(entered.wait(10))
            hold.write_text('hold before backlog read\n')
            for marker in ('v1','v2'):
                self.assertEqual(self.batch(writer,[{'objectID':'same','marker':marker}])[0],503)
            hold.unlink()
            deadline=time.monotonic()+10
            key=f"log/{self.identities['docs']}/{3:020}"
            while self.remote(key)[0]!=200:
                self.assertLess(time.monotonic(),deadline)
                time.sleep(.02)
            self.assertEqual(len(json.loads(self.remote(key)[1])['entries']),2)
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                snapshot=pool.submit(request,follower.base+'/1/indexes/docs/snapshot','POST',{})
                try:
                    time.sleep(.1)
                    self.assertFalse(snapshot.done(),'snapshot bypassed the whole-object boundary')
                    self.assertEqual(self.batch(writer,[{'objectID':'during','marker':'accepted'}])[0],200)
                finally:release.set()
                status,body,_=snapshot.result()
                self.assertEqual(status,200,body)
                note=json.loads(body)
                # Slots3+4 fit in one replay group, including the confirmed
                # 'during' write. The checkpoint must cover that whole group.
                self.assertEqual((note['log_number'],note['source_seq']),(4,5))
        finally:release.set()
        fresh=self.engine('snapshot-fresh',promote=False)
        self.assert_acknowledged_documents(fresh,{'accepted':{'marker':'before'},'during':{'marker':'accepted'}})
        self.assertEqual(api(fresh.base,'/1/indexes/docs/same')['marker'],'v2')

    def test_cancelled_promotion_settles_admitted_replay_before_retry(self):
        if self.profile=='release':
            self.skipTest('commit-delay fixture requires the local test-profile engine')
        candidate=self.engine('cancelled-candidate',promote=False,extra_env={
            'FLAPJACK_HA_POLL_INTERVAL_MS':'60000',
            'FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS':'500',
            'FLAPJACK_WRITE_QUEUE_TEST_COMMIT_DELAY_MS':'5000'})
        writer=self.engine()
        code,raw,_=self.batch(writer,[{'objectID':'before','marker':'from-log'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        self.assertEqual(self.promote(candidate,2)[0],408)
        # Retry while the first admitted replay task is still uncommitted.
        self.assertEqual(self.promote(candidate,2)[0],408)
        deadline=time.monotonic()+20
        while time.monotonic()<deadline:
            state=self.status(candidate)
            if state['role']=='writer':break
            # Repeating the same intent must join/reconcile its earlier task.
            self.promote(candidate,2)
            time.sleep(.02)
        state=self.status(candidate)
        self.assertEqual((state['role'],state['promotion_number'],state['source_seq']),('writer',2,1))
        self.assertEqual(api(candidate.base,'/1/indexes/docs/before')['marker'],'from-log')
        candidate.process.kill();candidate.process.wait()
        resumed=self.engine('cancelled-candidate',promote=False)
        self.assertEqual((self.status(resumed)['role'],self.status(resumed)['promotion_number'],self.status(resumed)['source_seq']),('writer',2,1))
        code,raw,_=self.batch(resumed,[{'objectID':'after','marker':'continues'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(resumed,json.loads(raw)['taskID'])
        self.assertEqual(self.status(resumed)['source_seq'],2)
        entries=[entry for obj in self.logs() for entry in obj['entries']]
        self.assertEqual([entry['seq'] for entry in entries],[1,2])
        self.assert_acknowledged_documents(resumed,{'before':{'marker':'from-log'},'after':{'marker':'continues'}})

    def test_standalone_large_harness_promotes_before_its_first_write(self):
        import sys
        from large import run_large
        output=self.output/self._testMethodName
        output.mkdir(parents=True,exist_ok=True)
        result=run_large(self.binary,self.store,output,count=16,size=1024,
            peak_method='kernel' if sys.platform=='linux' else 'sampled',
            work_dir=self.root/'large-work',tail_writes=3,small_records=True,
            probe_writes=False)
        self.assertTrue(result['all_document_payloads_match'])
        self.assertEqual(result['restored_documents'],result['primary_documents'])
