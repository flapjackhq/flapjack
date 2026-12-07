"""Bounded replay and scan-before-apply promotion HTTP proofs."""
import json
from step1_probe import api

class PromotionCases:
    def test_higher_intent_on_current_writer_adds_permanent_takeover(self):
        writer = self.engine()
        doc = {'objectID':'before-refresh','marker':'accepted'}
        code,raw,_=self.batch(writer,[doc]);self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        before = self.status(writer)
        status, raw, _ = self.promote(writer, 2)
        self.assertEqual(status,200,raw)
        after = self.status(writer)
        self.assertEqual(after['own_writer_id'],before['own_writer_id'])
        self.assertEqual(after['promotion_number'],2)
        self.assertEqual(after['source_seq'],before['source_seq'])
        self.assertEqual(after['takeover_slot'],before['last_applied_slot']+1)
        self.assertEqual(after['last_applied_slot'],after['takeover_slot'])
        code,raw,_=self.batch(writer,[{'objectID':'after-refresh','marker':'accepted'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        self.restore_matches_acks(writer,{'before-refresh':doc,'after-refresh':{'marker':'accepted'}})

    def test_promotion_scans_tail_before_applying_any_object(self):
        proxy = self.proxy()
        candidate = self.engine('scan-before-apply',proxy=proxy,promote=False,
            extra_env={'FLAPJACK_HA_POLL_INTERVAL_MS':'600000'})
        initial = self.status(candidate)
        writer = self.engine()
        expected = {}
        for n in range(8):
            doc={'objectID':f'scan-{n}','marker':f'kept-{n}'}
            self.assertEqual(self.batch(writer,[doc])[0],200)
            expected[doc['objectID']]=doc
        seen=[]
        def before_put(path,wire):
            obj=json.loads(wire)
            if obj['record_type']=='takeover' and obj['promotion_number']==2:
                journal=json.loads((self.root/'scan-before-apply/docs/ha-log-state.json').read_text())
                seen.append(journal['cursor'])
        proxy.before_log_put=before_put
        status,raw,_=self.promote(candidate,2)
        self.assertEqual(status,200,raw)
        self.assertTrue(seen,'takeover conditional create was not observed')
        self.assertEqual(seen[0]['slot'],initial['last_applied_slot'],
                         'candidate applied backlog before trying its takeover')
        self.assertEqual(seen[0]['source_seq'],initial['source_seq'])
        self.assert_acknowledged_documents(candidate,expected)

    def test_claimed_takeover_stays_nonwritable_and_resumes_after_disk_restart(self):
        import concurrent.futures,time
        hold=self.root/'hold-promotion-apply'
        hold.touch()
        candidate=self.engine('claim-gap',promote=False,extra_env={
            'FLAPJACK_HA_POLL_INTERVAL_MS':'600000',
            'FLAPJACK_HA_TEST_HOLD_PROMOTION_APPLY_FILE':str(hold)})
        initial_end=self.status(candidate)['end_confirmed_at_ms']
        writer=self.engine()
        doc={'objectID':'before-claim','marker':'accepted'}
        self.assertEqual(self.batch(writer,[doc])[0],200)
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            future=pool.submit(self.promote,candidate,2)
            try:
                deadline=time.monotonic()+10
                while True:
                    journal=json.loads((self.root/'claim-gap/docs/ha-log-state.json').read_text())
                    if journal.get('takeover_slot') is not None:break
                    self.assertLess(time.monotonic(),deadline,'candidate never stored its takeover')
                    time.sleep(.02)
                started=time.monotonic()
                state=self.status(candidate)
                self.assertLess(time.monotonic()-started,1,'promotion held journal across apply')
                self.assertFalse(state['writable'],'takeover/apply hold was not observable before writer readiness')
                self.assertEqual(state['state'],'following')
                self.assertEqual(state['end_confirmed_at_ms'],initial_end,'unapplied promotion refreshed follower End')
                self.assertLess(state['last_applied_slot'],state['takeover_slot'])
                self.assertEqual(self.batch(candidate,[{'objectID':'must-refuse'}])[0],503)
                claims=[o for o in self.logs(include_takeovers=True) if o['record_type']=='takeover' and o['promotion_number']==2]
                self.assertEqual(len(claims),1)
                candidate.process.kill();candidate.process.wait()
                # The restart is deliberately held too: startup must not expose
                # old Role::Writer authority while the claim is still unapplied.
                restart=pool.submit(self.engine,'claim-gap',promote=False,extra_env={
                    'FLAPJACK_HA_TEST_HOLD_PROMOTION_APPLY_FILE':str(hold)})
                time.sleep(.3)
                self.assertFalse(restart.done(),'restart exposed an unapplied takeover')
                persisted=json.loads((self.root/'claim-gap/docs/ha-log-state.json').read_text())
                self.assertLess(persisted['cursor']['slot'],persisted['takeover_slot'])
                hold.unlink()
                resumed=restart.result(timeout=30)
                self.assertEqual(self.status(resumed)['state'],'writer')
                self.assert_acknowledged_documents(resumed,{doc['objectID']:doc})
                self.assertEqual(self.batch(resumed,[{'objectID':'after-claim','marker':'accepted'}])[0],200)
                claims2=[o for o in self.logs(include_takeovers=True) if o['record_type']=='takeover' and o['promotion_number']==2]
                self.assertEqual(claims2,claims,'restart renumbered/recreated its takeover')
            finally:
                hold.unlink(missing_ok=True)
                try:future.result(timeout=10)
                except (OSError,TimeoutError):pass

    def test_unpaced_old_writer_promotes_with_backlog_within_sixty_seconds(self):
        import threading,time
        from step1_probe import request
        candidate=self.engine('busy-candidate',promote=False,extra_env={
            'FLAPJACK_HA_POLL_INTERVAL_MS':'600000'})
        writer=self.engine()
        accepted=[];attempts=[];stop=threading.Event()
        for n in range(30):
            doc={'objectID':f'backlog-{n}','marker':f'kept-{n}'}
            self.assertEqual(self.batch(writer,[doc])[0],200)
            accepted.append(doc)
        def traffic():
            n=0
            while not stop.is_set():
                doc={'objectID':f'unpaced-{n}','marker':str(n)}
                try:code,raw,_=self.batch(writer,[doc])
                except OSError:attempts.append('transport-error');return
                attempts.append(code)
                if code==200:accepted.append(doc)
                else:return
                n+=1
        worker=threading.Thread(target=traffic);worker.start()
        behind=self.status(writer)['last_applied_slot']-self.status(candidate)['last_applied_slot']
        started=time.monotonic()
        try:
            code,raw,_=request(candidate.base+'/internal/ha/promote','POST',
                {'tenant_id':'docs','promotion_number':2},timeout=65)
            self.assertEqual(code,200,raw)
            doc={'objectID':'first-new-writer','marker':'accepted'}
            self.assertEqual(self.batch(candidate,[doc])[0],200)
            elapsed=time.monotonic()-started
            self.assertLess(elapsed,60,'promotion did not finish under unpaced writes')
        finally:stop.set();worker.join(timeout=30)
        self.assertFalse(worker.is_alive())
        self.assertNotIn('transport-error',attempts)
        self.assertGreaterEqual(behind,31,'fixture did not start with a committed backlog')
        self.assertEqual(self.batch(writer,[{'objectID':'old-after-takeover'}])[0],503)
        objects=self.logs(include_takeovers=True)
        takeover=next(o['slot'] for o in objects if o['record_type']=='takeover' and o['promotion_number']==2)
        locations={entry['payload'].get('objectID') or entry['payload'].get('body',{}).get('_id'):obj['slot']
                   for obj in objects for entry in obj['entries']}
        stale=[doc['objectID'] for doc in accepted if locations.get(doc['objectID'],takeover)>=takeover]
        if stale:self.stop_for_safety('200 from a stale writer',{'ids':stale[:20]})
        self.assert_acknowledged_documents(candidate,{d['objectID']:d for d in accepted}|{doc['objectID']:doc})
        journal=json.loads((self.root/'busy-candidate/docs/ha-log-state.json').read_text())
        self.measurements['unpaced_promotion']={'promote_to_first_200_seconds':elapsed,
            'objects_behind_at_call':behind,'takeover_slots_lost':journal.get('promotion_slots_lost',0),
            'old_write_attempts':len(attempts),'refused_old_writes':sum(code!=200 for code in attempts),
            'stale_200s':0,'missing_accepted':0}

    def test_higher_intent_on_active_writer_under_live_writes(self):
        import threading,time
        writer=self.engine();accepted=[];accepted_tasks=[];attempts=[]
        stop=threading.Event();started=threading.Event()
        def traffic():
            n=0
            while not stop.is_set():
                doc={'objectID':f'refresh-live-{n}','marker':str(n)}
                try:code,raw,_=self.batch(writer,[doc])
                except OSError:attempts.append('transport-error');return
                attempts.append(code)
                if code==200:
                    accepted.append(doc);accepted_tasks.append(json.loads(raw)['taskID']);started.set()
                n+=1
        worker=threading.Thread(target=traffic);worker.start()
        try:
            self.assertTrue(started.wait(10))
            before=self.status(writer)
            t0=time.monotonic()
            code,raw,_=self.promote(writer,2)
            self.assertEqual(code,200,raw)
            after=self.status(writer)
            self.assertEqual(after['own_writer_id'],before['own_writer_id'])
            self.assertEqual(after['promotion_number'],2)
            self.assertTrue(after['writable'])
            final={'objectID':'refresh-live-final','marker':'accepted'}
            code,raw,_=self.batch(writer,[final]);self.assertEqual(code,200,raw)
            final_task=json.loads(raw)['taskID']
            elapsed=time.monotonic()-t0
        finally:stop.set();worker.join(timeout=30)
        self.assertFalse(worker.is_alive());self.assertNotIn('transport-error',attempts)
        # Preserve live concurrency and answer timing; publication is awaited
        # only after the producer has stopped, before the accepted-record read.
        for task in [*accepted_tasks,final_task]:self.wait_settings_published(writer,task)
        objects=self.logs(include_takeovers=True)
        claim=next(obj for obj in objects if obj['record_type']=='takeover' and obj['promotion_number']==2)
        self.assertEqual(sum(obj['slot']==claim['slot'] for obj in objects),1)
        self.assertTrue(all(obj['promotion_number']==2 for obj in objects if obj['slot']>claim['slot']))
        expected={d['objectID']:d for d in accepted}|{final['objectID']:final}
        self.restore_matches_acks(writer,expected)
        self.measurements['active_writer_higher_intent']={'seconds_to_first_new_200':elapsed,
            'write_attempts':len(attempts),'http200':sum(code==200 for code in attempts),
            'writes_refused':sum(code!=200 for code in attempts),
            'refusal_statuses':{str(code):attempts.count(code) for code in set(attempts) if code!=200},
            'takeover_slot':claim['slot'],'missing_accepted':0}

    def test_candidate_crashed_after_group_commit_skips_covered_objects_on_restart(self):
        import concurrent.futures,time
        from pathlib import Path
        candidate=self.engine('group-crash',promote=False,extra_env={
            'FLAPJACK_HA_POLL_INTERVAL_MS':'600000',
            'FLAPJACK_HA_TEST_PAUSE_AFTER_REPLAY_SEQ':'3'})
        writer=self.engine();docs=[]
        for n in range(3):
            doc={'objectID':f'group-{n}','marker':str(n)}
            self.assertEqual(self.batch(writer,[doc])[0],200);docs.append(doc)
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            future=pool.submit(self.promote,candidate,2)
            try:
                limit=time.monotonic()+10
                while 'HA replay paused after committed source sequence 3' not in Path(candidate.log.name).read_text():
                    self.assertLess(time.monotonic(),limit,'group commit pause not reached')
                    time.sleep(.02)
                journal=json.loads((self.root/'group-crash/docs/ha-log-state.json').read_text())
                self.assertEqual(journal['cursor']['slot'],0,'journal advanced within a multi-object commit group')
                self.assertEqual(journal['cursor']['source_seq'],0)
                self.assertEqual(journal['takeover_slot'],5)
                self.assertEqual(self.batch(candidate,[{'objectID':'group-must-refuse'}])[0],503)
                candidate.process.kill();candidate.process.wait()
                resumed=self.engine('group-crash',promote=False)
                state=self.status(resumed)
                self.assertEqual((state['state'],state['source_seq'],state['last_applied_slot']),('writer',3,5))
                self.assert_acknowledged_documents(resumed,{d['objectID']:d for d in docs})
                self.assertEqual(self.batch(resumed,[{'objectID':'group-after','marker':'accepted'}])[0],200)
                self.assertEqual([e['seq'] for obj in self.logs() for e in obj['entries']],[1,2,3,4])
            finally:
                if candidate.process.poll() is None:candidate.process.kill();candidate.process.wait()
                try:future.result(timeout=10)
                except (OSError,TimeoutError):pass

    def test_active_refresh_settles_exact_pending_batch_before_claim(self):
        from step1_probe import api
        proxy=self.proxy()
        writer=self.engine(proxy=proxy,io_timeout=500,extra_env={
            'FLAPJACK_HA_ACK_TIMEOUT_MS':'500','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1'})
        self.assertEqual(self.batch(writer,[{'objectID':'prior-200','marker':'kept'}])[0],200)
        proxy.mode='interrupt';proxy.read_error=True
        code,raw,headers=self.batch(writer,[{'objectID':'pending-503','marker':'whole'}])
        self.assertEqual(code,503,raw)
        self.assertEqual({k.lower():v for k,v in headers.items()}.get('x-flapjack-write-ambiguous'),'true')
        path=self.root/'data/docs/ha-log-state.json'
        pending=json.loads(path.read_text())
        wire=pending['pending_wire'];slot=json.loads(wire)['slot']
        code,raw,headers=self.promote(writer,2)
        self.assertEqual(code,503,raw)
        self.assertNotIn('x-flapjack-write-ambiguous',{k.lower():v for k,v in headers.items()})
        held=json.loads(path.read_text())
        self.assertEqual(held['promotion_intent'],2)
        self.assertEqual(held['pending_wire'],wire)
        self.assertEqual([o['promotion_number'] for o in self.logs(include_takeovers=True) if o['record_type']=='takeover'],[1])
        proxy.read_error=False;proxy.mode='normal'
        code,raw,_=self.promote(writer,2)
        self.assertEqual(code,200,raw)
        batches=self.logs(include_takeovers=True)
        stored=next(o for o in batches if o['slot']==slot)
        self.assertEqual(stored,json.loads(wire))
        self.assertEqual(self.status(writer)['takeover_slot'],slot+1)
        self.assertEqual(sum(o['batch_id']==stored['batch_id'] for o in batches),1)
        self.assert_acknowledged_documents(writer,{'prior-200':{'marker':'kept'}})
        self.assertEqual(api(writer.base,'/1/indexes/docs/pending-503')['marker'],'whole')

    def test_runtime_registration_reaches_eligible_end_under_unpaced_writes(self):
        import threading,time
        writer=self.engine();accepted=[];stop=threading.Event()
        for n in range(8):
            doc={'objectID':f'register-seed-{n}','marker':str(n)}
            self.assertEqual(self.batch(writer,[doc])[0],200);accepted.append(doc)
        def traffic():
            n=0
            while not stop.is_set():
                doc={'objectID':f'register-live-{n}','marker':str(n)}
                code,_,_=self.batch(writer,[doc])
                if code==200:accepted.append(doc)
                n+=1
        worker=threading.Thread(target=traffic);worker.start()
        try:
            follower=self.engine('runtime-busy',promote=False,extra_env={'FLAPJACK_HA_INDEX_IDENTITIES':None})
            started=time.monotonic()
            self.assertEqual(self.register(follower,self.registration_body())[0],202)
            state=self.wait_registered(follower,timeout=10)
            self.assertLess(time.time()*1000-state['end_confirmed_at_ms'],70000)
            self.assertFalse(state['writable'])
            elapsed=time.monotonic()-started
        finally:stop.set();worker.join(timeout=30)
        self.assertFalse(worker.is_alive())
        self.wait_document(follower,accepted[-1]['objectID'],accepted[-1])
        self.assert_acknowledged_documents(follower,{d['objectID']:d for d in accepted})
        self.measurements['busy_runtime_registration']={'register_to_eligible_seconds':elapsed,
            'accepted_documents_verified':len(accepted),'missing_accepted':0}
