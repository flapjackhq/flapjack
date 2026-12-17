"""Client task numbers identify one operation on one exact HA index."""
import http.client,json,os,shutil,subprocess,sys,threading,time,uuid
from urllib.parse import urlsplit
from step1_probe import request


def capture_prefix_follower_stack(fixture, follower):
    """Read only this fixture's failed follower; never dump arguments or data."""
    destination=fixture.output/fixture._testMethodName/'follower-stack.txt'
    destination.parent.mkdir(parents=True,exist_ok=True)
    with destination.open('w') as log:
        debugger=shutil.which('gdb')
        timeout=shutil.which('timeout') or shutil.which('gtimeout')
        if not debugger or not timeout or follower.process.poll() is not None:
            log.write('native follower stack unavailable (debugger absent or process exited)\n')
            return
        # Hosted Linux ptrace restricts sibling processes; the already-failed
        # fixture owns this exact, unreaped child. No provider/server is targeted.
        sudo=shutil.which('sudo') if sys.platform.startswith('linux') and os.geteuid()!=0 else None
        # Put the deadline INSIDE sudo, so its root-owned debugger group is
        # terminated even if the outer monitor is killed by Python's backstop.
        # Initialization precedes target attachment; ordinary -ex would leave
        # its initial stop frame and symbol loading outside these restrictions.
        command=([sudo,'-n'] if sudo else [])+[timeout,'--signal=TERM','--kill-after=1s','3s',debugger,'--batch','--nx',
            '-iex','set auto-load off','-iex','set debuginfod enabled off',
            '-iex','set print frame-arguments none','-iex','set print entry-values no',
            '-ex','thread apply all bt 32','-ex','detach','-p',str(follower.process.pid)]
        subprocess.run(command,stdout=log,stderr=subprocess.STDOUT,timeout=5,check=False)


class TaskCases:
    def assert_task_published_within_few_polls(self, engine, number):
        replies = []
        for _ in range(10):
            code, raw, _ = request(engine.base+f'/1/indexes/docs/task/{number}')
            self.assertEqual(code, 200, raw)
            reply = json.loads(raw); replies.append(reply)
            if reply.get('status') == 'published':
                self.assertGreater(reply.get('sourceSeq', 0), 0, reply)
                return reply['sourceSeq']
            time.sleep(.2)
        self.fail(f'no-effect task {number} remained unpublished after {len(replies)} polls: {replies}')

    def test_ha_no_effect_task_publishes_on_follower_restart_and_snapshot_restore(self):
        self.no_effect_task_history_case('0')

    def test_pipeline_no_effect_task_publishes_on_follower_restart_and_snapshot_restore(self):
        self.no_effect_task_history_case('1')

    def no_effect_task_history_case(self, pipeline):
        env = {'FLAPJACK_HA_PIPELINE': pipeline, 'FLAPJACK_HA_POLL_INTERVAL_MS': '25'}
        writer = self.engine(extra_env=env)
        follower = self.engine('no-effect-follower', promote=False, extra_env=env)
        settings = self.metadata_call(writer, 'PUT', 'settings', {'attributesForFaceting': ['marker']})
        self.wait_settings_published(writer, settings['taskID'])
        seed = {'objectID': 'seed', 'marker': 'retained'}
        code, raw, _ = self.batch(writer, [seed])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        self.wait_document(follower, 'seed', seed)
        calls = [
            ('missing-single/partial?createIfNotExists=false', {'value': 1}),
            ('batch', {'requests': [{'action': 'partialUpdateObjectNoCreate', 'body': {'objectID': 'missing', 'value': 1}}]}),
            ('batch', {'requests': []}),
            ('deleteByQuery', {'filters': 'marker:absent'}),
        ]
        positions = {}
        for suffix, body in calls:
            code, raw, _ = request(writer.base+'/1/indexes/docs/'+suffix, 'POST', body)
            self.assertEqual(code, 200, raw)
            number = json.loads(raw)['taskID']
            self.wait_settings_published(writer, number)
            positions[number] = self.assert_task_published_within_few_polls(follower, number)
            for missing in ['missing', 'missing-single']:
                self.assertEqual(request(follower.base+'/1/indexes/docs/'+missing)[0], 404)
        self.assertEqual(set(self.contents(follower)), {'seed'}, 'no-effect certificates created records')
        self.assertEqual(len(set(positions.values())), len(calls), positions)
        follower.process.kill(); follower.process.wait()
        restarted = self.engine('no-effect-follower', promote=False, extra_env=env)
        for number, sequence in positions.items():
            self.assertEqual(self.assert_task_published_within_few_polls(restarted, number), sequence)
        code, raw, _ = request(writer.base+'/1/indexes/docs/snapshot', 'POST', {})
        self.assertEqual(code, 200, raw)
        restored = self.engine('no-effect-restored', promote=False, extra_env=env)
        self.wait_document(restored, 'seed', seed)
        for number, sequence in positions.items():
            self.assertEqual(self.assert_task_published_within_few_polls(restored, number), sequence)
        self.assertEqual(self.promote(restarted, 2)[0], 200)
        for number, sequence in positions.items():
            self.assertEqual(self.assert_task_published_within_few_polls(restarted, number), sequence)
        # A real task certificate never certifies a neighbouring number or index.
        unknown = max(positions)+1000000
        self.assertEqual(request(restarted.base+f'/1/indexes/docs/task/{unknown}')[0], 404)
        # A never-accepted task has no replay frame; a fresh frontier can
        # transiently exceed its request budget just after takeover.
        for attempt in range(10):
            code, raw, _ = request(restored.base+f'/1/indexes/docs/task/{unknown}')
            if code != 503:
                break
            self.assertEqual(json.loads(raw).get('message'), 'Index is temporarily unavailable', raw)
            if attempt < 9:
                time.sleep(.2)
        self.assertEqual(code, 200, raw)
        self.assertEqual(json.loads(raw)['status'], 'notPublished')

    def test_ha_sorted_view_task_position_uses_primary_status_namespace(self):
        writer=self.engine();follower=self.engine('position-follower',promote=False)
        self.configure_ha_views(writer)
        changed=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':7})
        self.wait_settings_published(writer,changed['taskID'])
        self.wait_replica_task_published(follower,changed['taskID'])
        for copy in [writer,follower]:
            code,raw,_=request(copy.base+f'/1/indexes/price-a/task/{changed["taskID"]}')
            self.assertEqual(code,200,raw);required=json.loads(raw)['sourceSeq']
            primary=self.status(copy)
            code,raw,_=request(copy.base+'/internal/ha/status?tenant_id=price-a')
            self.assertEqual(code,200,raw);view=json.loads(raw)
            self.assertEqual(view['identity'],primary['identity'])
            self.assertEqual(view['source_seq'],primary['source_seq'])
            self.assertGreaterEqual(view['source_seq'],required)
            self.assertEqual(request(copy.base+'/internal/ha/status?tenant_id=unregistered')[0],404)

    def test_ha_task_source_sequence_covers_rows_and_noop_acceptance(self):
        writer=self.engine()
        code,raw,_=request(writer.base+'/1/indexes/docs/batch','POST',{'requests':[]})
        self.assertEqual(code,200,raw);empty=json.loads(raw)['taskID']
        self.wait_settings_published(writer,empty)
        code,raw,_=request(writer.base+f'/1/indexes/docs/task/{empty}')
        self.assertEqual(code,200,raw);self.assertEqual(json.loads(raw).get('sourceSeq'),1)
        # Every accepted no-effect task now owns one canonical row before the seed.
        code,raw,_=self.batch(writer,[{'objectID':'before','counter':1}])
        self.assertEqual(code,200,raw);seed=json.loads(raw)['taskID']
        self.wait_settings_published(writer,seed)
        code,raw,_=request(writer.base+f'/1/indexes/docs/task/{seed}')
        self.assertEqual(code,200,raw);seed_status=json.loads(raw)
        self.assertEqual(seed_status['status'],'published')
        self.assertEqual(seed_status.get('sourceSeq'),2,seed_status)
        code,raw,_=request(writer.base+'/1/indexes/docs/batch','POST',{'requests':[]})
        self.assertEqual(code,200,raw);noop=json.loads(raw)['taskID']
        self.wait_settings_published(writer,noop)
        # An unrelated later write must not move the no-op's captured position.
        code,raw,_=self.batch(writer,[{'objectID':'after','counter':2},{'objectID':'also-after','counter':3}])
        self.assertEqual(code,200,raw);later=json.loads(raw)['taskID']
        self.wait_settings_published(writer,later)
        for prefix in ['/1/indexes/docs/task/','/1/task/']:
            code,raw,_=request(writer.base+prefix+str(noop))
            self.assertEqual(code,200,raw);status=json.loads(raw)
            self.assertEqual(status['status'],'published')
            self.assertEqual(status.get('sourceSeq'),3,status)
        code,raw,_=request(writer.base+f'/1/indexes/docs/task/{later}')
        self.assertEqual(code,200,raw);self.assertEqual(json.loads(raw).get('sourceSeq'),5)
        settings=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':7})
        self.wait_settings_published(writer,settings['taskID'])
        code,raw,_=request(writer.base+f'/1/indexes/docs/task/{settings["taskID"]}')
        self.assertEqual(code,200,raw);self.assertEqual(json.loads(raw).get('sourceSeq'),6)
        self.assertEqual(self.status(writer)['source_seq'],6)

    def no_row_refuses_superseded_writer(self, suffix, body):
        # Keep the idle observer outside this bounded schedule: confirmation
        # itself must discover the takeover, with no earlier background probe.
        writer = self.engine(extra_env={'FLAPJACK_HA_POLL_INTERVAL_MS': '600000'})
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'marker': 'kept'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        follower = self.engine('successor', promote=False)
        self.wait_document(follower, 'seed', {'objectID': 'seed', 'marker': 'kept'})
        self.assertEqual(self.promote(follower, 2)[0], 200)
        self.assertTrue(self.status(writer)['writable'], 'fixture already observed takeover')
        code, raw, _ = request(writer.base+'/1/indexes/docs/'+suffix, 'POST', body)
        self.assertEqual(code, 503, (suffix, code, raw))
        self.assertFalse(self.status(writer)['writable'])

    def test_zero_row_delete_query_probes_before_success(self):
        self.no_row_refuses_superseded_writer('deleteByQuery', {'filters': 'objectID:missing'})

    def test_zero_row_empty_batch_probes_before_success(self):
        self.no_row_refuses_superseded_writer('batch', {'requests': []})

    def test_zero_row_missing_partial_batch_probes_before_success(self):
        self.no_row_refuses_superseded_writer('batch', {'requests': [
            {'action': 'partialUpdateObjectNoCreate', 'body': {'objectID': 'missing', 'value': 1}}]})

    def test_zero_row_confirmation_waits_for_earlier_local_rows(self):
        proxy = self.proxy()
        writer = self.engine(proxy=proxy)
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'marker': 'kept'}])
        self.assertEqual(code, 200, raw)
        seed_task = json.loads(raw)['taskID']
        self.wait_settings_published(writer, seed_task)
        # The short ACK budget belongs to the fault experiment, not initial
        # indexing on a shared runner. Reopen the same owned, published data.
        writer.close()
        writer = self.engine(proxy=proxy, extra_env={'FLAPJACK_HA_ACK_TIMEOUT_MS': '500'})
        # Publication was observed before closing the seed writer. This setup
        # checks its record after reopen, not a separate task-history contract.
        self.assert_acknowledged_documents(writer, {'seed': {'marker': 'kept'}})
        local_tail = self.root / 'data/docs/committed_seq'
        before = int(local_tail.read_text())
        proxy.mode = 'interrupt'
        code, raw, _ = request(writer.base+'/1/indexes/docs/seed', 'DELETE')
        self.assertEqual(code, 503, raw)
        # DELETE is deliberately unconfirmed; inspect the local application as
        # part of the fault setup rather than treating its503 as a publication.
        deadline = time.monotonic()+5
        while request(writer.base+'/1/indexes/docs/seed')[0] != 404 or int(local_tail.read_text()) <= before:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        pending = int(local_tail.read_text())
        self.assertGreater(pending, self.status(writer)['source_seq'])
        code, raw, _ = request(writer.base+'/1/indexes/docs/batch', 'POST', {'requests': []})
        self.assertEqual(code, 503, raw)
        proxy.mode = 'normal'
        deadline = time.monotonic()+5
        while self.status(writer)['source_seq'] < pending:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.01)
        code, raw, _ = request(writer.base+'/1/indexes/docs/batch', 'POST', {'requests': []})
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])

    def test_ha_document_task_is_published_on_new_writer_after_takeover(self):
        writer=self.engine()
        follower=self.engine('follower',promote=False)
        code,raw,_=self.batch(writer,[{'objectID':'retained','marker':'accepted'}])
        self.assertEqual(code,200,raw)
        number=json.loads(raw)['taskID']
        self.wait_document(follower,'retained',{'objectID':'retained','marker':'accepted'})
        self.assertEqual(self.promote(follower,2)[0],200)
        code,raw,_=request(follower.base+f'/1/indexes/docs/task/{number}')
        self.assertEqual(code,200,raw)
        self.assertEqual(json.loads(raw)['status'],'published')
        self.assert_acknowledged_documents(follower,{'retained':{'marker':'accepted'}})


    def test_ha_every_logged_call_number_publishes_after_takeover(self):
        writer=self.engine();follower=self.engine('follower',promote=False)
        calls=[
            ('POST','',{'objectID':'seed','group':'remove','counter':1}),
            ('PUT','put',{'group':'remove'}),
            ('POST','batch',{'requests':[{'action':'addObject','body':{'objectID':'batch','group':'remove'}}]}),
            ('POST','seed/partial',{'counter':{'_operation':'Increment','value':1}}),
            ('PUT','seed/partial',{'marker':'whole'}),
            ('DELETE','put',None),
            ('POST','batch',{'requests':[{'action':'deleteObject','body':{'objectID':'batch'}}]}),
            ('POST','deleteByQuery',{'filters':'group:remove'}),
            ('PUT','settings',{'hitsPerPage':7}),
            ('PUT','rules/r1',{'objectID':'r1','consequence':{}}),
            ('POST','rules/batch',[{'objectID':'r2','consequence':{}}]),
            ('DELETE','rules/r1',None),
            ('POST','rules/clear',{}),
            ('PUT','synonyms/s1',{'objectID':'s1','type':'synonym','synonyms':['oak','tree']}),
            ('POST','synonyms/batch',[{'objectID':'s2','type':'synonym','synonyms':['pine','tree']}]),
            ('DELETE','synonyms/s1',None),
            ('POST','synonyms/clear',{}),
            ('POST','',{'objectID':'clear-me'}),
            ('POST','clear',{}),
        ]
        numbers=[]
        # Facet configuration is installed through the same published settings
        # contract before using a filter; its task is part of the census too.
        prepared=self.metadata_call(writer,'PUT','settings',{'attributesForFaceting':['group']})
        self.wait_settings_published(writer,prepared['taskID']);numbers.append(('settings/facet',prepared['taskID']))
        for method,suffix,body in calls:
            code,raw,_=request(writer.base+'/1/indexes/docs'+('/'+suffix if suffix else ''),method,body)
            self.assertEqual(code,201 if method=='POST' and not suffix else 200,(method,suffix,raw))
            result=json.loads(raw);number=result['taskID'];numbers.append((method+' '+suffix,number))
            if suffix=='settings':self.wait_settings_published(writer,number)
        self.wait_metadata_matches(follower,self.metadata_view(writer))
        self.assertEqual(self.promote(follower,2)[0],200)
        failures=[]
        for label,number in numbers:
            code,raw,_=request(follower.base+f'/1/indexes/docs/task/{number}')
            if code!=200 or json.loads(raw).get('status')!='published':failures.append((label,number,code,raw.decode()))
        self.measurements['task_takeover_census']={'calls':len(numbers),'failed':failures}
        self.assertEqual(failures,[])

    def test_ha_no_effect_tasks_still_publish_after_takeover(self):
        writer=self.engine();follower=self.engine('follower',promote=False)
        self.assertEqual(self.batch(writer,[{'objectID':'seed','marker':'kept'}])[0],200)
        settings=self.metadata_call(writer,'PUT','settings',{'attributesForFaceting':['marker']})
        self.wait_settings_published(writer,settings['taskID'])
        numbers=[]
        for path,body in [('batch',{'requests':[]}),('deleteByQuery',{'filters':'marker:absent'})]:
            code,raw,_=request(writer.base+'/1/indexes/docs/'+path,'POST',body)
            self.assertEqual(code,200,raw);number=json.loads(raw)['taskID'];numbers.append(number)
            code,raw,_=request(writer.base+f'/1/indexes/docs/task/{number}')
            self.assertEqual(code,200,raw);self.assertEqual(json.loads(raw)['status'],'published')
        self.wait_document(follower,'seed',{'objectID':'seed','marker':'kept'})
        self.assertEqual(self.promote(follower,2)[0],200)
        for number in numbers:self.assert_task_published_within_few_polls(follower, number)

    def test_ha_task_lookup_binds_exact_index_name(self):
        self.identities['docs_child']='child-'+uuid.uuid4().hex[:12]
        writer=self.engine()
        code,raw,_=self.batch(writer,[{'objectID':'child','marker':'issued-here'}],tenant='docs_child')
        self.assertEqual(code,200,raw);number=json.loads(raw)['taskID']
        self.assertEqual(request(writer.base+f'/1/indexes/docs_child/task/{number}')[0],200)
        self.assertEqual(request(writer.base+f'/1/indexes/docs/task/{number}')[0],404)

    def test_ha_settings_internal_source_task_is_never_client_visible(self):
        writer=self.engine();result=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':7})
        self.wait_settings_published(writer,result['taskID'])
        rows=self.committed_rows()
        source=next(row['payload']['_flapjack_task_id'] for row in rows if row['op_type']=='settings')
        for route in [f'/1/task/{source}',f'/1/indexes/docs/task/{source}']:
            self.assertEqual(request(writer.base+route)[0],404)
        self.assertEqual(request(writer.base+f'/1/indexes/docs/task/{result["taskID"]}')[0],200)

    def unlogged_task_counter_case(self,older):
        gate=self.root/'unlogged-settings';env={'FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1','FLAPJACK_HA_POLL_INTERVAL_MS':'25'}
        follower=self.engine('follower',promote=False,extra_env=env) if older else None
        writer=self.engine(extra_env={**env,'FLAPJACK_HA_TEST_SETTINGS_HANDOFF_GATE':str(gate)})
        self.assertEqual(self.batch(writer,[{'objectID':'seed','marker':'kept'}])[0],200)
        result=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':7});number=result['taskID']
        deadline=time.monotonic()+10
        while not gate.with_suffix('.reached').exists():
            self.assertLess(time.monotonic(),deadline);time.sleep(.01)
        self.assertFalse(any(row['op_type']=='settings' for row in self.committed_rows()),'N must have no row')
        code,raw,_=request(writer.base+f'/1/indexes/docs/task/{number}')
        self.assertEqual(code,200,raw);self.assertEqual(json.loads(raw)['status'],'notPublished')
        if follower is None:follower=self.engine('follower',promote=False,extra_env=env)
        self.wait_document(follower,'seed',{'objectID':'seed','marker':'kept'})
        writer.process.kill();writer.process.wait()
        self.assertEqual(self.promote(follower,2)[0],200)
        first=None;last=None;turn=0;expected={'seed':{'marker':'kept'}};deadline=time.monotonic()+120
        # Advance the shared issuer counter cheaply, stopping immediately before
        # N. The following real document write then exposes any reuse of N.
        while last is None or last<number-1:
            self.assertLess(time.monotonic(),deadline,{'number':number,'last':last,'reservations':turn})
            self.assertLess(turn,100000)
            code,raw,_=request(follower.base+'/1/indexes/docs/batch','POST',{'requests':[]})
            self.assertEqual(code,200,raw)
            last=json.loads(raw)['taskID'];first=first if first is not None else last;turn+=1
        doc={'objectID':'at-resumed-counter','marker':'new-writer'}
        code,raw,_=self.batch(follower,[doc]);self.assertEqual(code,200,raw)
        written=json.loads(raw)['taskID'];self.assertGreater(written,last)
        self.wait_settings_published(follower,written)
        expected[doc['objectID']]={'marker':'new-writer'}
        for extra in range(3):
            doc={'objectID':'past-'+str(extra),'marker':'past-N'}
            code,raw,_=self.batch(follower,[doc]);self.assertEqual(code,200,raw)
            self.wait_settings_published(follower,json.loads(raw)['taskID'])
            expected[doc['objectID']]={'marker':'past-N'}
        self.measurements['unlogged_counter_'+('older' if older else 'newer')]={'N':number,'first_new_number':first,'last_reserved_number':last,'first_written_number':written,'reservations':turn,'writes_at_or_past_N':4}
        self.assertEqual(request(follower.base+f'/1/indexes/docs/task/{number}')[0],404,'unlogged settings N was attributed to a different write')
        self.assert_acknowledged_documents(follower,expected)

    def test_ha_unlogged_settings_number_stays_unknown_with_older_follower(self):
        self.unlogged_task_counter_case(True)

    def test_ha_unlogged_settings_number_stays_unknown_with_newer_follower(self):
        self.unlogged_task_counter_case(False)

    def test_ha_task_split_across_log_objects_is_not_published_from_a_prefix(self):
        tracing={'RUST_LOG':'warn,flapjack_write_timing=debug','FLAPJACK_LOG_FORMAT':'json'}
        proxy=self.proxy();writer=self.engine(proxy=proxy,extra_env={**tracing,'FLAPJACK_HA_ACK_TIMEOUT_MS':'350','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1'})
        follower=self.engine('follower',promote=False,extra_env=tracing)
        original=self.store.request;entered,release=threading.Event(),threading.Event();held=[];prefix=[]
        def hold(path,method='GET',body=None,headers=None):
            if method=='PUT' and '/log/' in path:
                obj=json.loads(body)
                if obj.get('record_type')=='batch':
                    if obj['entries'][0]['payload'].get('_flapjack_ha_task',{}).get('ordinal',0)>0:
                        held.append(obj);entered.set()
                        if not release.wait(30):raise TimeoutError('second task object not released')
                    else:prefix.append(obj)
            return original(path,method,body,headers)
        self.store.request=hold
        docs=[{'objectID':f'row-{i}','padding':'x'*45000} for i in range(200)]
        try:
            code,raw,_=self.batch(writer,docs);self.assertEqual(code,503,raw)
            self.assertTrue(entered.wait(10),'task did not span two capped log objects')
            number=held[0]['entries'][0]['payload']['_flapjack_ha_task']['number']
            # HTTP batch collection may reorder unrelated IDs. Observe a row
            # from the actual first object, not an input-order assumption.
            self.assertTrue(prefix,'first task object was not observed')
            first_id=prefix[0]['entries'][0]['payload']['objectID']
            expected=next(doc for doc in docs if doc['objectID']==first_id)
            try:self.wait_document(follower,first_id,expected)
            except AssertionError:
                try:capture_prefix_follower_stack(self,follower)
                except Exception as error:print('prefix stack capture failed: '+type(error).__name__,file=sys.stderr)
                raise
            for engine in (writer,follower):
                status,reply,_=request(engine.base+f'/1/indexes/docs/task/{number}')
                self.assertIn(status,(200,404),reply)
                if status==200:self.assertEqual(json.loads(reply)['status'],'notPublished')
        finally:release.set()
        deadline=time.monotonic()+15
        for engine in (writer,follower):
            while True:
                status,reply,_=request(engine.base+f'/1/indexes/docs/task/{number}')
                if status==200 and json.loads(reply)['status']=='published':break
                self.assertLess(time.monotonic(),deadline,reply);time.sleep(.02)
        rows=[obj for obj in self.logs() if any(e['payload'].get('_flapjack_ha_task',{}).get('number')==number for e in obj['entries'])]
        self.assertGreaterEqual(len(rows),2)
        ordinals=[e['payload']['_flapjack_ha_task']['ordinal'] for obj in rows for e in obj['entries'] if e['payload'].get('_flapjack_ha_task',{}).get('number')==number]
        self.assertEqual(ordinals,list(range(200)))
        self.assertEqual(self.promote(follower,2)[0],200)
        self.assertEqual(json.loads(request(follower.base+f'/1/indexes/docs/task/{number}')[1])['status'],'published')
        self.assert_acknowledged_documents(follower,{d['objectID']:d for d in docs})
        writer.process.kill();writer.process.wait()
        self.restore_matches_acks(follower,{d['objectID']:d for d in docs})
        self.measurements['split_task']={'documents':200,'log_objects':len(rows),'premature_published':0}

    def test_ha_disconnected_document_retry_joins_original_task(self):
        proxy=self.proxy();writer=self.engine(proxy=proxy,io_timeout=30000)
        self.assertEqual(self.batch(writer,[{'objectID':'counter','counter':0}])[0],200)
        before=self.status(writer)['source_seq']
        original=self.store.request;entered,release=threading.Event(),threading.Event()
        tasks=[]
        def hold(path,method='GET',body=None,headers=None):
            if method=='PUT' and '/log/' in path:
                obj=json.loads(body)
                if obj.get('record_type')=='batch':
                    tasks.extend(e['payload']['_flapjack_ha_task']['number'] for e in obj['entries'])
                    entered.set()
                    if not release.wait(15):raise TimeoutError('retry control never released')
            return original(path,method,body,headers)
        self.store.request=hold
        body={'requests':[{'action':'partialUpdateObject','body':{'objectID':'counter','counter':{'_operation':'Increment','value':1}}}]}
        target=urlsplit(writer.base)
        connection=http.client.HTTPConnection(target.hostname,target.port,timeout=10)
        # Match the fixture's normal authentication without logging it.
        from step1_probe import _ENGINE_HEADERS
        headers={**_ENGINE_HEADERS[writer.base],'Content-Type':'application/json'}
        replies=[]
        try:
            connection.request('POST','/1/indexes/docs/batch',json.dumps(body),headers)
            self.assertTrue(entered.wait(10),'first task did not reach remote confirmation')
            connection.close()
            # A closed socket cancels the HTTP handler, not its queued operation.
            time.sleep(.1)
            retry=threading.Thread(target=lambda:replies.append(request(writer.base+'/1/indexes/docs/batch','POST',body)))
            retry.start();time.sleep(.1);release.set();retry.join(10)
            self.assertFalse(retry.is_alive())
            self.assertEqual(len(replies),1)
            code,raw,_=replies[0];self.assertEqual(code,200,raw)
            number=json.loads(raw)['taskID']
            self.assertEqual(set(tasks),{number})
            self.assertEqual(self.status(writer)['source_seq'],before+1)
            self.assertEqual(json.loads(request(writer.base+'/1/indexes/docs/counter')[1])['counter'],1)
            self.assertEqual(json.loads(request(writer.base+f'/1/indexes/docs/task/{number}')[1])['status'],'published')
            self.measurements['disconnected_retry']={'original_and_retry_tasks':len(set(tasks)),'counter':1,'extra_log_rows':1}
        finally:
            connection.close();release.set();self.store.request=original

    def test_ha_two_connected_identical_senders_remain_two_tasks(self):
        import concurrent.futures
        proxy=self.proxy();writer=self.engine(proxy=proxy,io_timeout=30000)
        original=self.store.request;entered,release=threading.Event(),threading.Event()
        def hold(path,method='GET',body=None,headers=None):
            if method=='PUT' and '/log/' in path and json.loads(body).get('record_type')=='batch':
                entered.set()
                if not release.wait(15):raise TimeoutError('connected senders never released')
            return original(path,method,body,headers)
        self.store.request=hold
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
                first=pool.submit(self.batch,writer,[{'objectID':'same','marker':'same'}])
                self.assertTrue(entered.wait(10))
                second=pool.submit(self.batch,writer,[{'objectID':'same','marker':'same'}])
                try:
                    deadline=time.monotonic()+10
                    while len(self.committed_rows())<2:
                        self.assertLess(time.monotonic(),deadline,'second connected sender was adopted instead of admitted')
                        time.sleep(.01)
                    self.assertFalse(first.done());self.assertFalse(second.done())
                finally:release.set()
                replies=[first.result(10),second.result(10)]
                for code,raw,_ in replies:self.assertEqual(code,200,raw)
                numbers=[json.loads(raw)['taskID'] for _,raw,_ in replies]
                self.assertEqual(len(set(numbers)),2)
                self.assertEqual(self.status(writer)['source_seq'],2)
                self.measurements['connected_identical_senders']={'tasks':2,'log_rows':2}
        finally:release.set();self.store.request=original

    def test_ha_write_phase_timers_cover_slow_remote_confirmation(self):
        from pathlib import Path
        proxy=self.proxy();writer=self.engine(proxy=proxy,extra_env={'RUST_LOG':'warn,flapjack_write_timing=debug','FLAPJACK_LOG_FORMAT':'json'})
        original=self.store.request
        def delayed(path,method='GET',body=None,headers=None):
            if method=='PUT' and '/log/' in path and json.loads(body).get('record_type')=='batch':time.sleep(.25)
            return original(path,method,body,headers)
        self.store.request=delayed
        try:
            code,raw,_=self.batch(writer,[{'objectID':f'row-{i}','payload':'x'*16000} for i in range(32)])
            self.assertEqual(code,200,raw)
        finally:self.store.request=original
        required={'http_preflight','prepare_batch','oplog_append','writer_commit','ha_s3_create_confirm','oplog_read_segment_hold'}
        deadline=time.monotonic()+5
        while True:
            events=[]
            for line in Path(writer.log.name).read_text().splitlines(keepends=True):
                if not line.startswith('{') or not line.endswith('\n'):continue
                event=json.loads(line)
                if event.get('target')=='flapjack_write_timing':events.append(event['fields'])
            phases={event['phase'] for event in events}
            if required<=phases:break
            self.assertLess(time.monotonic(),deadline,{'missing':sorted(required-phases)})
            time.sleep(.01) # Observe asynchronous event publication; never resend the write.
        remote=[event for event in events if event['phase']=='ha_s3_create_confirm' and event.get('task_ids') not in (None,'[]')]
        self.assertTrue(remote)
        self.assertGreaterEqual(max(event['elapsed_ms'] for event in remote),250)
        tasks=[event.get('task_ids') for event in events if event['phase']=='writer_commit']
        self.assertTrue(any(task in tasks for task in (event.get('task_ids') for event in remote)))
        self.assertTrue(all(event['elapsed_ms']>=0 for event in events if 'elapsed_ms' in event))
        mappings=[event for event in events if event['phase']=='batch_map']
        self.assertTrue(any(json.loads(event['task_numbers'])==[json.loads(raw)['taskID']] for event in mappings))
        mapping=next(event for event in mappings if json.loads(event['task_numbers'])==[json.loads(raw)['taskID']])
        confirmed=next(event for event in remote if event['task_ids']==mapping['task_ids'])
        holds=[event for event in events[events.index(mapping):events.index(confirmed)+1] if event['phase']=='oplog_read_segment_hold']
        self.assertEqual(len(holds),1,'the task uploader, not just startup recovery, must measure its lock hold')
        self.measurements['write_phase_timers']={'phases':sorted(phases),'remote_delay_ms':250,'remote_observed_ms':max(event['elapsed_ms'] for event in remote)}

    def test_ha_completed_record_task_reads_published_on_its_index_after_same_disk_restart(self):
        writer=self.engine()
        kept={'objectID':'before-restart','marker':'acknowledged'}
        code,raw,_=self.batch(writer,[kept]);self.assertEqual(code,200,raw)
        old_number=json.loads(raw)['taskID']
        self.wait_settings_published(writer,old_number)
        writer.process.kill();writer.process.wait()
        resumed=self.engine(promote=False)
        # Publication was observed before shutdown. The in-memory task map is
        # not recovered; the index task route answers from the client task row
        # the final native APPLY commit recorded, covered by both applied and confirmed. The engine-wide
        # route stays memory only.
        self.assert_acknowledged_documents(resumed,{kept['objectID']:kept})
        code,raw,_=request(resumed.base+f'/1/indexes/docs/task/{old_number}')
        self.assertEqual(code,200,raw)
        body=json.loads(raw)
        self.assertEqual((body['status'],body['pendingTask']),('published',False),raw)
        code,raw,_=request(resumed.base+f'/1/task/{old_number}')
        self.assertEqual(code,404,raw)
        after={'objectID':'after-restart','marker':'new-publication'}
        code,raw,_=self.batch(resumed,[after]);self.assertEqual(code,200,raw)
        new_number=json.loads(raw)['taskID'];self.assertGreater(new_number,old_number)
        self.wait_settings_published(resumed,new_number)
        self.assert_acknowledged_documents(resumed,{doc['objectID']:doc for doc in (kept,after)})

    def test_pipeline6_metadata_task_history_survives_same_disk_restart(self):
        writer=self.engine()
        calls=[
            ('PUT','settings',{'hitsPerPage':7}),
            ('PUT','rules/history',{'objectID':'history','consequence':{}}),
            ('PUT','synonyms/history',{'objectID':'history','type':'synonym','synonyms':['oak','tree']}),
        ]
        numbers=[]
        for method,suffix,body in calls:
            result=self.metadata_call(writer,method,suffix,body)
            self.wait_settings_published(writer,result['taskID'])
            numbers.append(result['taskID'])
        expected=self.metadata_view(writer)
        writer.process.kill();writer.process.wait()
        resumed=self.engine(promote=False)
        self.assertEqual(self.metadata_view(resumed),expected)
        for number in numbers:
            code,raw,_=request(resumed.base+f'/1/indexes/docs/task/{number}')
            self.assertEqual(code,200,(number,raw))
            body=json.loads(raw)
            self.assertEqual((body['status'],body['pendingTask']),('published',False),raw)
            self.assertGreater(body['sourceSeq'],0,raw)
            self.assertEqual(request(resumed.base+f'/1/task/{number}')[0],404)

    def native_destination_rights(self, operation, scope, secured):
        import base64, hashlib, hmac
        # Key administration is deliberately unavailable once HA is enabled.
        setup = self.engine(enabled=False, promote=False)
        code, raw, _ = request(setup.base+'/1/keys', 'POST', {
            'acl': ['search', 'addObject'],
            'indexes': ['docs', 'second'] if secured else ['docs'],
        })
        self.assertEqual(code, 200)
        key = json.loads(raw)['key']
        if secured:
            params = 'restrictIndices=docs'
            signature = hmac.new(key.encode(), params.encode(), hashlib.sha256).hexdigest()
            key = base64.b64encode((signature+params).encode()).decode()
        setup.close()
        writer = self.engine()
        for name in ['docs', 'second']:
            code, raw, _ = self.batch(writer, [{'objectID': 'kept', 'owner': name}], tenant=name)
            self.assertEqual(code, 200, raw)
            self.wait_settings_published(writer, json.loads(raw)['taskID'], tenant=name)
        body = {'operation': operation, 'destination': 'second'}
        if scope:
            body['scope'] = scope
        before = self.committed_rows()
        code, raw, _ = request(writer.base+'/1/indexes/docs/operation', 'POST', body,
                               {'X-Algolia-API-Key': key})
        answer = json.loads(raw)
        # Check effects before the response assertion, including on the old409.
        self.assertEqual(self.committed_rows(), before)
        for name in ['docs', 'second']:
            read_code, record, _ = request(writer.base+f'/1/indexes/{name}/kept')
            self.assertEqual((read_code, json.loads(record)),
                             (200, {'objectID': 'kept', 'owner': name}))
        self.assertEqual((code, answer),
                         (403, {'message': 'Invalid Application-ID or API key', 'status': 403}))

    def test_ha_native_copy_destination_parent(self):
        self.native_destination_rights('copy', None, False)

    def test_ha_native_copy_destination_secured(self):
        self.native_destination_rights('copy', None, True)

    def test_ha_native_scoped_copy_destination_parent(self):
        self.native_destination_rights('copy', ['settings'], False)

    def test_ha_native_scoped_copy_destination_secured(self):
        self.native_destination_rights('copy', ['settings'], True)

    def test_ha_native_move_destination_parent(self):
        self.native_destination_rights('move', None, False)

    def test_ha_native_move_destination_secured(self):
        self.native_destination_rights('move', None, True)

    def test_ha_native_copy_and_move_create_no_task_before_or_after_takeover(self):
        writer = self.engine()
        follower = self.engine('follower', promote=False)
        seed = {'objectID': 'seed', 'marker': 'kept'}
        code, raw, _ = self.batch(writer, [seed])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        self.wait_document(follower, 'seed', seed)
        def check(engine):
            before = self.committed_rows()
            for operation, scope in [('copy', None), ('copy', ['settings']), ('move', None)]:
                body = {'operation': operation, 'destination': 'second'}
                if scope:
                    body['scope'] = scope
                code, raw, _ = request(engine.base+'/1/indexes/docs/operation', 'POST', body)
                self.assertEqual(json.loads(raw), {
                    'message': 'This operation is not available on a high-availability index',
                    'status': 409,
                })
                self.assertEqual(code, 409)
                self.assertNotIn('taskID', json.loads(raw))
            self.assertEqual(self.committed_rows(), before)
            self.assert_acknowledged_documents(engine, {'seed': {'marker': 'kept'}})
        check(writer)
        self.assertEqual(self.promote(follower, 2)[0], 200)
        check(follower)

    def test_ha_native_malformed_operation_has_extractor_refusal(self):
        writer = self.engine()
        seed = {'objectID':'seed','marker':'kept'}
        code, raw, _ = self.batch(writer, [seed])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        before = self.committed_rows()
        replies = []
        self.measurements['native_operation_json_rejections'] = replies
        for body, expected, fragment in [
            ({}, 422, b'missing field `operation`'),
            (b'{', 400, b'Failed to parse the request body as JSON'),
        ]:
            code, raw, headers = request(writer.base+'/1/indexes/docs/operation', 'POST', body)
            self.assertEqual(code, expected, raw)
            self.assertIn(fragment, raw)
            self.assertNotIn(b'taskID', raw)
            content_type = next(value for name, value in headers.items() if name.lower()=='content-type')
            replies.append({'status':code,'body':json.loads(raw),'content_type':content_type})
            self.assertTrue(content_type.startswith('application/json'), content_type)
            self.assertEqual(json.loads(raw)['status'], expected)
        self.assertEqual(self.committed_rows(), before)
        self.assert_acknowledged_documents(writer, {'seed':{'marker':'kept'}})
        self.measurements['native_operation_json_rejections'] = replies
