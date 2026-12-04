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
        writer=self.engine();self.assertEqual(self.batch(writer,[{'objectID':'old','marker':'retired'}])[0],200)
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
        self.assertEqual(self.batch(resumed,[{'objectID':'new','marker':'replacement'}])[0],200)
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
