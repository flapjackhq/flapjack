"""Retirement fences exact identities and owns every possible remote effect."""
import concurrent.futures,json,threading,time,uuid
from step1_probe import request


class RetirementCases:
    def test_ha_retire_current_writer_stops_writes_and_uploads(self):
        proxy=self.proxy();writer=self.engine(proxy=proxy)
        self.assertEqual(self.batch(writer,[{'objectID':'retained','marker':'accepted'}])[0],200)
        code,raw,_=request(writer.base+'/internal/ha/indexes','DELETE',{
            'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
        self.assertIn(code,(200,503),raw)
        if code==200:self.assertFalse((self.root/'data/docs').exists(),'done must already be complete')
        deadline=time.monotonic()+15
        while request(writer.base+'/internal/ha/status?tenant_id=docs')[0]!=404:
            self.assertLess(time.monotonic(),deadline,'owned retirement did not finish')
            time.sleep(.02)
        self.assertFalse((self.root/'data/docs').exists())
        uploads=len(proxy.puts)
        for number in range(5):
            code,raw,_=self.batch(writer,[{'objectID':str(number),'marker':'must-refuse'}])
            if code==200:self.stop_for_safety('200 from a stale writer',{'phase':'after retire','response':raw.decode()})
        time.sleep(.1)
        self.assertEqual(len(proxy.puts),uploads,'retired identity uploaded again')
        self.measurements['retire']={'writes_refused':5,'further_uploads':0}

    def test_ha_retire_waits_for_snapshot_put_held_before_storage(self):
        proxy=self.proxy();writer=self.engine(proxy=proxy)
        self.assertEqual(self.batch(writer,[{'objectID':'one','marker':'accepted'}])[0],200)
        original=self.store.request;entered,release=threading.Event(),threading.Event()
        def hold(path,method='GET',body=None,headers=None):
            if method=='PUT' and path.split('?',1)[0].endswith('.tar.gz'):
                entered.set()
                if not release.wait(30):raise TimeoutError('snapshot upload not released')
            return original(path,method,body,headers)
        self.store.request=hold
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            snapshot=pool.submit(request,writer.base+'/1/indexes/docs/snapshot','POST',{})
            try:
                self.assertTrue(entered.wait(15),'archive did not reach pre-storage hold')
                keys_before=self.registration_object_keys()
                retire=pool.submit(request,writer.base+'/internal/ha/indexes','DELETE',{
                    'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
                code,raw,_=retire.result(timeout=5)
                self.assertEqual(code,503,raw)
                self.assertNotEqual(json.loads(raw).get('status'),'removed')
                self.assertEqual(self.registration_object_keys(),keys_before,'hold must precede storage')
            finally:release.set()
            snapshot.result(timeout=20)
        deadline=time.monotonic()+15
        while True:
            code,raw,_=request(writer.base+'/internal/ha/status?tenant_id=docs')
            if code==404:break
            self.assertLess(time.monotonic(),deadline,raw)
            time.sleep(.02)
        self.assertFalse((self.root/'data/docs').exists())
        final_keys=self.registration_object_keys()
        time.sleep(.3)
        self.assertEqual(self.registration_object_keys(),final_keys,'retired snapshot added a late key')
        self.assertFalse(any(key.endswith('.tar.gz.json') for key in final_keys),'retired snapshot published its note')
        for _ in range(3):
            code,raw,_=self.batch(writer,[{'objectID':'stale'}])
            if code==200:self.stop_for_safety('200 from a stale writer',{'phase':'retire completed','response':raw.decode()})
        self.measurements['retire_snapshot']={'pre_storage_held':True,'refusals':3,'late_keys':0}

    def test_ha_retire_holds_historical_uncertain_put_after_same_slot_success(self):
        proxy=self.proxy();writer=self.engine(proxy=proxy,extra_env={
            'FLAPJACK_HA_IO_TIMEOUT_MS':'3000','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1','FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS':'900'})
        code,raw,_=self.batch(writer,[{'objectID':'seed','marker':'kept'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        original=self.store.request;entered,release,stored=threading.Event(),threading.Event(),threading.Event()
        lock=threading.Lock();held={}
        def hold(path,method='GET',body=None,headers=None):
            first=False
            if method=='PUT' and '/log/' in path and json.loads(body).get('record_type')=='batch':
                with lock:
                    if not held:held['path']=path;first=True
            if first:
                entered.set()
                if not release.wait(120):raise TimeoutError('original PUT not released')
                result=original(path,method,body,headers);stored.set();return result
            return original(path,method,body,headers)
        self.store.request=hold
        try:
            code,raw,_=self.batch(writer,[{'objectID':'confirmed-by-resend','marker':'accepted'}])
            self.assertEqual(code,200,raw)
            self.wait_settings_published(writer,json.loads(raw)['taskID'])
            self.assertTrue(entered.is_set())
            self.assertFalse(stored.is_set(),'original request must remain before storage')
            self.assertEqual(original(held['path'],'GET')[0],200,'resend must have confirmed the same slot')
            code,raw,_=request(writer.base+'/internal/ha/indexes','DELETE',{
                'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
            self.assertIn(code,(200,503),raw)
            deadline=time.monotonic()+75
            done=code==200
            while not done and time.monotonic()<deadline:
                status,_,_=request(writer.base+'/internal/ha/status?tenant_id=docs')
                if status==404:done=True;break
                # A held outcome is an immediate ordinary503, unlike a still-
                # running operation's one-second timeout. It can never claim done.
                retry,reply,_=request(writer.base+'/internal/ha/indexes','DELETE',{
                    'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
                if retry==200:done=True;break
                if retry==503 and (b'not settled' in reply or b'Retirement is held' in reply):
                    self.assertTrue((self.root/'data/docs').exists())
                    self.assertTrue(list((self.root/'data').glob('.ha-log-put-*.json')),'hold must retain its original uncertain attempt')
                    self.measurements['uncertain_retire']={'confirmed_resend':True,'retire_done':False,'retirement_held':True}
                    break
                time.sleep(.05)
            if done:
                self.assertFalse((self.root/'data/docs').exists())
                self.assertIn(original(held['path'],'DELETE')[0],(200,204))
                release.set();self.assertTrue(stored.wait(10))
                late=original(held['path'],'GET')[0]
                self.measurements['uncertain_retire']={'confirmed_resend':True,'retire_done':True,'late_status':late}
                self.assertEqual(late,404,'retire claimed done, but the original timed-out PUT recreated its deleted key')
            else:
                self.assertTrue(self.measurements.get('uncertain_retire',{}).get('retirement_held'),'retirement neither finished nor reported a safe hold')
        finally:
            release.set();stored.wait(10)

    def test_ha_retire_holds_uncertainty_created_while_settling_journal(self):
        proxy=self.proxy();writer=self.engine(proxy=proxy,extra_env={
            'FLAPJACK_HA_IO_TIMEOUT_MS':'3000','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1','FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS':'900',
            'FLAPJACK_HA_ACK_TIMEOUT_MS':'350','FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC':'docs'})
        original=self.store.request;entered,release,stored=threading.Event(),threading.Event(),threading.Event()
        lock=threading.Lock();held={}
        def hold(path,method='GET',body=None,headers=None):
            first=False
            if method=='PUT' and '/log/' in path and json.loads(body).get('record_type')=='batch':
                with lock:
                    if not held:held['path']=path;first=True
            if first:
                entered.set()
                if not release.wait(120):raise TimeoutError('original PUT not released')
                result=original(path,method,body,headers);stored.set();return result
            return original(path,method,body,headers)
        self.store.request=hold
        try:
            code,raw,_=self.batch(writer,[{'objectID':'confirmed-by-resend','marker':'accepted'}])
            self.assertEqual(code,503,raw)
            pending_deadline=time.monotonic()+10
            while not json.loads((self.root/'data/docs/ha-log-state.json').read_text()).get('pending_wire'):
                self.assertLess(time.monotonic(),pending_deadline,'write never reached journal sync')
                time.sleep(.01)
            self.assertFalse(entered.is_set(),'journal pause must precede every PUT attempt')
            self.assertFalse(list((self.root/'data').glob('.ha-log-put-*.json')))
            code,raw,_=request(writer.base+'/internal/ha/indexes','DELETE',{
                'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
            self.assertIn(code,(200,503),raw)
            self.assertTrue(entered.wait(5),'retire did not settle the recorded pending slot')
            deadline=time.monotonic()+75
            done=code==200
            while not done and time.monotonic()<deadline:
                status,_,_=request(writer.base+'/internal/ha/status?tenant_id=docs')
                if status==404:done=True;break
                # A held outcome is an immediate ordinary503, unlike a still-
                # running operation's one-second timeout. It can never claim done.
                retry,reply,_=request(writer.base+'/internal/ha/indexes','DELETE',{
                    'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
                if retry==200:done=True;break
                if retry==503 and (b'not settled' in reply or b'Retirement is held' in reply):
                    self.assertTrue((self.root/'data/docs').exists())
                    self.assertTrue(list((self.root/'data').glob('.ha-log-put-*.json')),'hold must retain its original uncertain attempt')
                    self.measurements['uncertain_retire']={'confirmed_resend':True,'retire_done':False,'retirement_held':True}
                    break
                time.sleep(.05)
            if done:
                self.assertFalse((self.root/'data/docs').exists())
                self.assertIn(original(held['path'],'DELETE')[0],(200,204))
                release.set();self.assertTrue(stored.wait(10))
                late=original(held['path'],'GET')[0]
                self.measurements['uncertain_retire']={'confirmed_resend':True,'retire_done':True,'late_status':late}
                self.assertEqual(late,404,'retire claimed done, but the original timed-out PUT recreated its deleted key')
            else:
                self.assertTrue(self.measurements.get('uncertain_retire',{}).get('retirement_held'),'retirement neither finished nor reported a safe hold')
        finally:
            release.set();stored.wait(10)

    def retire_until_done(self,engine,identity=None):
        deadline=time.monotonic()+15
        while True:
            code,raw,_=request(engine.base+'/internal/ha/indexes','DELETE',{'tenant_id':'docs','identity':identity or self.identities['docs'],'retire':True})
            if code in (200,404):return code
            self.assertEqual(code,503,raw);self.assertLess(time.monotonic(),deadline,raw);time.sleep(.02)

    def test_ha_retired_identity_is_fenced_after_restart_without_deleting_replacement(self):
        writer=self.engine()
        code,raw,_=self.batch(writer,[{'objectID':'old','marker':'retired'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        old=self.identities['docs'];self.retire_until_done(writer)
        self.assertEqual(self.register(writer,self.registration_body())[0],409)
        writer.process.kill();writer.process.wait()
        resumed=self.engine(promote=False)
        self.assertEqual(request(resumed.base+'/internal/ha/status?tenant_id=docs')[0],404)
        self.assertFalse((self.root/'data/docs').exists())
        self.assertEqual(self.register(resumed,self.registration_body())[0],409)
        replacement='replacement-'+uuid.uuid4().hex[:12]
        self.assertEqual(self.register(resumed,self.registration_body(identity=replacement))[0],202)
        self.wait_registered(resumed);self.assertEqual(self.promote(resumed,1)[0],200)
        code,raw,_=self.batch(resumed,[{'objectID':'new','marker':'replacement'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(resumed,json.loads(raw)['taskID'])
        code,raw,_=request(resumed.base+'/internal/ha/indexes','DELETE',{'tenant_id':'docs','identity':old,'retire':True})
        self.assertEqual(code,409,raw)
        self.assertEqual(self.status(resumed)['identity'],replacement)
        self.assert_acknowledged_documents(resumed,{'new':{'marker':'replacement'}})

    def test_ha_legacy_untracked_registry_refuses_retire_done(self):
        writer=self.engine();self.assertEqual(self.batch(writer,[{'objectID':'kept','marker':'legacy'}])[0],200)
        writer.process.kill();writer.process.wait()
        registry=self.root/'data/ha-registrations.json'
        if not registry.exists():
            registry=next(p for p in (self.root/'data').glob('*.json') if 'remote_put_tracking_complete' in p.read_text())
        data=json.loads(registry.read_text());data.pop('remote_put_tracking_complete',None);registry.write_text(json.dumps(data))
        resumed=self.engine(promote=False)
        code,raw,_=request(resumed.base+'/internal/ha/indexes','DELETE',{'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
        self.assertEqual(code,503,raw)
        deadline=time.monotonic()+10
        while b'Retirement is held' not in raw:
            self.assertLess(time.monotonic(),deadline,raw)
            code,raw,_=request(resumed.base+'/internal/ha/indexes','DELETE',{'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
            self.assertEqual(code,503,raw)
        self.assertTrue((self.root/'data/docs').exists())
        self.assertNotEqual(self.batch(resumed,[{'objectID':'refused'}])[0],200)
        resumed.process.kill();resumed.process.wait()
        again=self.engine(promote=False)
        code,raw,_=request(again.base+'/internal/ha/indexes','DELETE',{'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
        self.assertEqual(code,503,raw)
        self.assertTrue((self.root/'data/docs').exists())

    def uncertain_retire_owner_case(self,plain_remove):
        proxy=self.proxy();writer=self.engine(proxy=proxy,extra_env={'FLAPJACK_HA_IO_TIMEOUT_MS':'3000','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1','FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS':'900'})
        follower=self.engine('follower',promote=False) if plain_remove else None
        code,raw,_=self.batch(writer,[{'objectID':'seed','marker':'accepted'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        original=self.store.request;entered,release,stored=threading.Event(),threading.Event(),threading.Event();lock=threading.Lock();held=[]
        def hold(path,method='GET',body=None,headers=None):
            first=False
            if method=='PUT' and '/log/' in path and json.loads(body).get('record_type')=='batch':
                with lock:
                    if not held:held.append(path);first=True
            if first:
                entered.set()
                if not release.wait(60):raise TimeoutError('original PUT not released')
                result=original(path,method,body,headers);stored.set();return result
            return original(path,method,body,headers)
        self.store.request=hold
        try:
            code,raw,_=self.batch(writer,[{'objectID':'confirmed','marker':'resend'}])
            self.assertEqual(code,200,raw)
            self.wait_settings_published(writer,json.loads(raw)['taskID'])
            self.assertTrue(entered.is_set());self.assertFalse(stored.is_set())
            if plain_remove:
                self.wait_document(follower,'confirmed',{'marker':'resend'})
                self.assertEqual(self.promote(follower,2)[0],200)
                code,raw,_=self.remove_registration(writer);self.assertEqual(code,200,raw)
                self.assertFalse((self.root/'data/docs').exists())
            else:
                code,raw,_=request(writer.base+'/internal/ha/indexes','DELETE',{'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
                self.assertEqual(code,503,raw)
            writer.process.kill();writer.process.wait()
            resumed=self.engine(proxy=proxy,promote=False,extra_env={'FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS':'900'})
            deadline=time.monotonic()+15
            while True:
                code,raw,_=request(resumed.base+'/internal/ha/indexes','DELETE',{'tenant_id':'docs','identity':self.identities['docs'],'retire':True})
                self.assertEqual(code,503,raw)
                if b'Retirement is held' in raw:break
                self.assertLess(time.monotonic(),deadline,raw)
            self.assertTrue(list((self.root/'data').glob('.ha-log-put-*.json')))
            self.assertFalse(stored.is_set())
            self.assertNotEqual(self.batch(resumed,[{'objectID':'refused'}])[0],200)
            self.measurements['retire_owner_'+('removed' if plain_remove else 'restarted')]={'retire_done':False,'uncertainty_survived':True}
        finally:release.set();stored.wait(10)

    def test_ha_retire_uncertainty_survives_plain_removal_and_restart(self):
        self.uncertain_retire_owner_case(True)

    def test_ha_retire_uncertainty_survives_retired_engine_restart(self):
        self.uncertain_retire_owner_case(False)

    def retirement_pending_store_fault(self,mode):
        proxy=self.proxy();writer=self.engine(proxy=proxy,extra_env={'FLAPJACK_HA_PIPELINE':'0','FLAPJACK_HA_ACK_TIMEOUT_MS':'350','FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC':'docs','FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS':'2'})
        code,raw,_=self.batch(writer,[{'objectID':'ambiguous','marker':'whole'}]);self.assertEqual(code,503,raw)
        state=self.root/'data/docs/ha-log-state.json';deadline=time.monotonic()+5
        while not json.loads(state.read_text()).get('pending_wire'):
            self.assertLess(time.monotonic(),deadline,'no synced pending wire');time.sleep(.01)
        self.assertFalse(list((self.root/'data').glob('.ha-log-put-*.json')))
        recorded=json.loads(state.read_text());wire=recorded['pending_wire'].encode();slot=json.loads(recorded['pending_wire'])['slot']
        original=self.store.request;counts={'GET':0,'PUT':0};attempts=[]
        def fault(path,method='GET',body=None,headers=None):
            if '/log/' in path and method in counts:
                counts[method]+=1
                if method=='PUT':attempts.append((path,body,{k.lower():v for k,v in (headers or {}).items()}))
                if method=='GET':return (503 if mode=='get-error' else 404),b'',{}
                return 503,b'',{}
            return original(path,method,body,headers)
        self.store.request=fault
        try:
            registry=self.root/'data/.ha-indexes.json';before_registry=registry.read_bytes()
            begin=time.monotonic();code,raw,_=request(writer.base+'/internal/ha/indexes','DELETE',{'tenant_id':'docs','identity':self.identities['docs'],'retire':True});elapsed=time.monotonic()-begin
            self.assertEqual(code,503,raw)
            self.assertEqual(registry.read_bytes(),before_registry,'refused settlement durably marked the identity retired')
            at_reply=dict(counts);time.sleep(.45);after=dict(counts)
        finally:
            self.store.request=original
            # Finish only this owned retirement after removing its controlled failure.
            deadline=time.monotonic()+8
            while request(writer.base+'/internal/ha/status?tenant_id=docs')[0]!=404:
                self.assertLess(time.monotonic(),deadline,'owned settlement did not clean up')
                request(writer.base+'/internal/ha/indexes','DELETE',{'tenant_id':'docs','identity':self.identities['docs'],'retire':True});time.sleep(.02)
        self.measurements[self._testMethodName]={'mode':mode,'retire_status':code,'reply_seconds':elapsed,'requests_at_reply':at_reply,'requests_450ms_later':after,'background_requests_after_reply':sum(after.values())-sum(at_reply.values())}
        logged=self.logs();self.assertEqual(len(logged),1,logged);self.assertEqual(logged[0]['slot'],slot)
        for path,body,headers in attempts:
            self.assertTrue(path.endswith(f'/{slot:020}'),path);self.assertEqual(body,wire);self.assertEqual(headers.get('if-none-match'),'*')
        self.assertEqual(after,at_reply,'retirement kept retrying after its held reply instead of ending one bounded settlement round')
    def test_ha_retire_pending_get_error_has_no_background_retry_after_held_reply(self):self.retirement_pending_store_fault('get-error')
    def test_ha_retire_pending_404_failed_resend_has_no_background_retry_after_held_reply(self):self.retirement_pending_store_fault('missing-and-put-error')
    def retired_delete_crash_fixture(self, mode, uncertain=False):
        import shutil
        writer=self.engine(extra_env={'FLAPJACK_HA_PIPELINE':'0'})
        code,raw,_=self.batch(writer,[{'objectID':'seed','marker':'published-before-delete'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        writer.process.kill();writer.process.wait()
        registry=self.root/'data/.ha-indexes.json'
        value=json.loads(registry.read_text())
        value.setdefault('retired_identities',[]).append(['docs',self.identities['docs']])
        registry.write_text(json.dumps(value))
        state=self.root/'data/docs/ha-log-state.json'
        if mode=='folder':shutil.rmtree(state.parent)
        elif mode=='journal':state.unlink()
        elif mode=='corrupt':state.write_text('{not-json')
        elif mode=='foreign':
            journal=json.loads(state.read_text());journal['identity']='unrelated-identity'
            state.write_text(json.dumps(journal))
        else:raise AssertionError(mode)
        marker=self.root/'data'/('.ha-log-put-'+self.identities['docs']+'-delete-crash.json')
        if uncertain:
            marker.write_text(json.dumps({'tenant':'docs','identity':self.identities['docs'],
                'key':'log/'+self.identities['docs']+'/00000000000000000003'}))
        resumed=self.engine(promote=False,extra_env={'FLAPJACK_HA_PIPELINE':'0',
            'FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS':'2'})
        return resumed,state,marker

    def retire_crash_copy(self,engine):
        return request(engine.base+'/internal/ha/indexes','DELETE',{
            'tenant_id':'docs','identity':self.identities['docs'],'retire':True})

    def check_retired_delete_crash_image(self,mode):
        # This is the exact durable crash image after the authorized delete
        # removed its journal, before registration forgetting could finish.
        resumed,state,_=self.retired_delete_crash_fixture(mode)
        for expected in (200,404):
            code,raw,_=self.retire_crash_copy(resumed)
            self.assertEqual(code,expected,raw)
            self.assertFalse(state.parent.exists(),'completed delete left a local folder')

    def test_ha_retire_missing_folder_after_delete_crash_finishes_idempotently(self):
        self.check_retired_delete_crash_image('folder')

    def test_ha_retire_missing_journal_after_partial_delete_crash_finishes_idempotently(self):
        self.check_retired_delete_crash_image('journal')

    def test_ha_retire_missing_journal_does_not_bypass_uncertain_upload_grace(self):
        resumed,state,marker=self.retired_delete_crash_fixture('journal',uncertain=True)
        code,raw,_=self.retire_crash_copy(resumed);self.assertEqual(code,503,raw)
        first=json.loads(marker.read_text());self.assertIn('ended_at_ms',first)
        code,raw,_=self.retire_crash_copy(resumed);self.assertEqual(code,503,raw)
        self.assertEqual(json.loads(marker.read_text()),first)
        self.assertTrue(state.parent.exists())
        time.sleep(max(0,(first['ended_at_ms']+2000-time.time_ns()//1_000_000)/1000)+.01)
        code,raw,_=self.retire_crash_copy(resumed);self.assertEqual(code,200,raw)
        self.assertFalse(state.parent.exists());self.assertFalse(marker.exists())

    def check_retired_bad_journal_stays_held(self,mode):
        resumed,state,_=self.retired_delete_crash_fixture(mode)
        before=state.read_bytes()
        for _ in range(2):
            code,raw,_=self.retire_crash_copy(resumed);self.assertEqual(code,503,raw)
            self.assertTrue(state.parent.exists());self.assertEqual(state.read_bytes(),before)

    def test_ha_retire_corrupt_journal_removes_only_local_copy_after_barriers(self):
        resumed,state,_=self.retired_delete_crash_fixture('corrupt')
        code,raw,_=self.retire_crash_copy(resumed);self.assertEqual(code,200,raw)
        self.assertFalse(state.parent.exists())
        self.assertEqual(self.retire_crash_copy(resumed)[0],404)
        fresh=self.engine('retired-corrupt-restore',promote=False)
        self.assert_acknowledged_documents(fresh,{'seed':{'marker':'published-before-delete'}})

    def test_ha_retire_foreign_journal_is_not_treated_as_interrupted_delete(self):
        self.check_retired_bad_journal_stays_held('foreign')
    def legacy_retirement_fixture(self):
        writer=self.engine()
        for tenant in ('docs','second'):
            status,raw,_=self.batch(writer,[{'objectID':'kept','marker':tenant}],tenant=tenant)
            self.assertEqual(status,200,raw)
            self.wait_settings_published(writer,json.loads(raw)['taskID'],tenant=tenant)
        writer.process.kill();writer.process.wait()
        registry=self.root/'data/.ha-indexes.json'
        data=json.loads(registry.read_text());data.pop('remote_put_tracking_complete',None)
        registry.write_text(json.dumps(data))
        marker=self.root/'data'/('.ha-log-put-'+self.identities['docs']+'-legacy.json')
        marker.write_text(json.dumps({'tenant':'docs','identity':self.identities['docs'],
            'key':'log/'+self.identities['docs']+'/00000000000000000003'}))
        return registry

    def legacy_retire(self,engine,tenant='docs'):
        return request(engine.base+'/internal/ha/indexes','DELETE',{
            'tenant_id':tenant,'identity':self.identities[tenant],'retire':True})

    def test_ha_legacy_retirement_quarantine_survives_restart_and_is_per_identity(self):
        registry=self.legacy_retirement_fixture()
        config={'FLAPJACK_HA_UPLOAD_OUTCOME_GRACE_SECS':'2'}
        resumed=self.engine(promote=False,extra_env=config)
        code,raw,_=self.legacy_retire(resumed);self.assertEqual(code,503,raw)
        marker=self.root/'data'/('.ha-log-put-'+self.identities['docs']+'-legacy.json')
        self.assertIn('ended_at_ms',json.loads(marker.read_text()))
        code,raw,_=self.legacy_retire(resumed);self.assertEqual(code,503,raw)
        self.assertTrue((self.root/'data/docs').exists())
        self.assertNotEqual(self.batch(resumed,[{'objectID':'refused'}])[0],200)
        resumed.process.kill();resumed.process.wait()
        again=self.engine(promote=False,extra_env=config)
        code,raw,_=self.legacy_retire(again);self.assertEqual(code,503,raw)
        time.sleep(2.05)
        code,raw,_=self.legacy_retire(again);self.assertEqual(code,200,raw)
        self.assertFalse((self.root/'data/docs').exists())
        code,raw,_=self.legacy_retire(again);self.assertEqual(code,404,raw)
        self.assertFalse(json.loads(registry.read_text()).get('remote_put_tracking_complete',False))
        code,raw,_=self.legacy_retire(again,'second');self.assertEqual(code,503,raw)
        self.assertTrue((self.root/'data/second').exists())
        time.sleep(2.05)
        code,raw,_=self.legacy_retire(again,'second');self.assertEqual(code,200,raw)
        self.assertFalse((self.root/'data/second').exists())
        self.assertFalse(json.loads(registry.read_text()).get('remote_put_tracking_complete',False))

    def held_retirement_crash_case(self, cause, phase):
        import concurrent.futures
        import uuid
        writer = self.engine()
        seed = {'objectID': 'retirement-seed', 'marker': 'acknowledged'}
        code, raw, _ = self.batch(writer, [seed]); self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        writer.process.kill(); writer.process.wait()
        writer = self.engine(extra_env={'FLAPJACK_HA_ACK_TIMEOUT_MS': '350',
            'FLAPJACK_HA_TEST_PAUSE_AFTER_JOURNAL_SYNC': 'docs'})
        code, raw, _ = self.batch(writer, [{'objectID': 'ambiguous-retirement', 'marker': 'whole'}])
        self.assertEqual(code, 503, raw)
        state = self.root/'data/docs/ha-log-state.json'; deadline = time.monotonic()+5
        while not json.loads(state.read_text()).get('pending_wire'):
            self.assertLess(time.monotonic(), deadline, 'no immutable pending record'); time.sleep(.01)
        writer.process.kill(); writer.process.wait()
        journal = json.loads(state.read_text()); pending = json.loads(journal['pending_wire'])
        key = f"log/{self.identities['docs']}/{pending['slot']:020}"
        self.assertEqual(self.remote(key)[0], 404)
        if cause == 'invalid':
            pending['entries'][0]['payload']['body']['marker'] = 'invalid-digest'
            journal['pending_wire'] = json.dumps(pending, separators=(',', ':'))
            state.write_text(json.dumps(journal))
        else:
            self.assertEqual(cause, 'occupied')
            pending['batch_id'] = str(uuid.uuid4())
            occupied = json.dumps(pending, separators=(',', ':')).encode()
            self.assertEqual(self.remote(key, 'PUT', occupied, {'If-None-Match': '*'})[0], 200)
        before = self.remote(key)[:2]
        def assert_remote_unchanged():
            code, raw, _ = self.remote(key)
            self.assertEqual(code, before[0], 'retirement changed remote slot occupancy')
            if code == 200:
                self.assertEqual(raw, before[1], 'retirement changed the occupied remote bytes')
        gate = self.root/'retirement-stop'
        options = {'FLAPJACK_HA_TEST_RETIRE_GATE': str(gate),
                   'FLAPJACK_HA_TEST_RETIRE_TENANT': 'docs',
                   'FLAPJACK_HA_TEST_RETIRE_PHASE': phase}
        resumed = self.engine(promote=False, extra_env=options)
        deadline = time.monotonic()+5
        while self.status(resumed)['state'] != 'needs_rebuild':
            self.assertLess(time.monotonic(), deadline, 'fixture did not hold its index'); time.sleep(.01)
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            retiring = pool.submit(self.retire_crash_copy, resumed)
            try:
                deadline = time.monotonic()+5
                while not gate.with_suffix('.reached').exists():
                    if retiring.done():
                        code, raw, _ = retiring.result()
                        if b'Retirement is held' in raw:
                            self.assertEqual(code, 200, raw)
                    self.assertLess(time.monotonic(), deadline, 'retirement never reached '+phase)
                    time.sleep(.01)
                self.assertEqual(gate.with_suffix('.reached').read_text(), phase)
                registry = json.loads((self.root/'data/.ha-indexes.json').read_text())
                marked = ['docs', self.identities['docs']] in registry.get('retired_identities', [])
                self.assertEqual(marked, phase != 'before_mark')
                self.assertEqual(state.parent.exists(), phase in ('before_mark', 'after_mark'))
                self.assertEqual('docs' in registry['indexes'], phase != 'after_forget')
                resumed.process.kill(); resumed.process.wait()
            finally:
                gate.with_suffix('.release').write_text('continue')
            try:
                response = retiring.result(timeout=5)
                self.assertEqual(response[0], 503, response[1])
            except OSError:
                pass
        restarted = self.engine(promote=False)
        code, raw, _ = self.retire_crash_copy(restarted)
        self.assertEqual(code, 404 if phase == 'after_forget' else 200, raw)
        self.assertFalse(state.parent.exists())
        self.assertEqual(request(restarted.base+'/internal/ha/status?tenant_id=docs')[0], 404)
        self.assertEqual(self.retire_crash_copy(restarted)[0], 404)
        assert_remote_unchanged()
        restarted.process.kill(); restarted.process.wait()
        again = self.engine(promote=False)
        self.assertEqual(self.retire_crash_copy(again)[0], 404)
        self.assertFalse(state.parent.exists(), 'retired bootstrap recreated the local copy')
        fresh = self.engine('retirement-history-proof', promote=False)
        actual = self.assert_acknowledged_documents(fresh, {seed['objectID']: seed})
        self.assertEqual('ambiguous-retirement' in actual, cause == 'occupied')
        assert_remote_unchanged()

    def test_ha_retire_invalid_pending_crash_before_mark(self):
        self.held_retirement_crash_case('invalid', 'before_mark')

    def test_ha_retire_invalid_pending_crash_after_mark(self):
        self.held_retirement_crash_case('invalid', 'after_mark')

    def test_ha_retire_invalid_pending_crash_after_delete(self):
        self.held_retirement_crash_case('invalid', 'after_delete')

    def test_ha_retire_invalid_pending_crash_after_forget(self):
        self.held_retirement_crash_case('invalid', 'after_forget')

    def test_ha_retire_occupied_pending_crash_before_mark(self):
        self.held_retirement_crash_case('occupied', 'before_mark')

    def test_ha_retire_occupied_pending_crash_after_mark(self):
        self.held_retirement_crash_case('occupied', 'after_mark')

    def test_ha_retire_occupied_pending_crash_after_delete(self):
        self.held_retirement_crash_case('occupied', 'after_delete')

    def test_ha_retire_occupied_pending_crash_after_forget(self):
        self.held_retirement_crash_case('occupied', 'after_forget')
