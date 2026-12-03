"""Client task numbers identify one operation on one exact HA index."""
import json,threading,time,uuid
from step1_probe import request


class TaskCases:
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

    def test_ha_no_row_tasks_publish_on_issuer_then_are_unknown_after_takeover(self):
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
        for number in numbers:self.assertEqual(request(follower.base+f'/1/indexes/docs/task/{number}')[0],404)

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
        expected[doc['objectID']]={'marker':'new-writer'}
        for extra in range(3):
            doc={'objectID':'past-'+str(extra),'marker':'past-N'}
            self.assertEqual(self.batch(follower,[doc])[0],200);expected[doc['objectID']]={'marker':'past-N'}
        self.measurements['unlogged_counter_'+('older' if older else 'newer')]={'N':number,'first_new_number':first,'last_reserved_number':last,'first_written_number':written,'reservations':turn,'writes_at_or_past_N':4}
        self.assertEqual(request(follower.base+f'/1/indexes/docs/task/{number}')[0],404,'unlogged settings N was attributed to a different write')
        self.assert_acknowledged_documents(follower,expected)

    def test_ha_unlogged_settings_number_stays_unknown_with_older_follower(self):
        self.unlogged_task_counter_case(True)

    def test_ha_unlogged_settings_number_stays_unknown_with_newer_follower(self):
        self.unlogged_task_counter_case(False)

    def test_ha_task_split_across_log_objects_is_not_published_from_a_prefix(self):
        proxy=self.proxy();writer=self.engine(proxy=proxy,extra_env={'FLAPJACK_HA_ACK_TIMEOUT_MS':'350','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1'})
        follower=self.engine('follower',promote=False)
        original=self.store.request;entered,release=threading.Event(),threading.Event();held=[]
        def hold(path,method='GET',body=None,headers=None):
            if method=='PUT' and '/log/' in path:
                obj=json.loads(body)
                if obj.get('record_type')=='batch' and obj['entries'][0]['payload'].get('_flapjack_ha_task',{}).get('ordinal',0)>0:
                    held.append(obj);entered.set()
                    if not release.wait(30):raise TimeoutError('second task object not released')
            return original(path,method,body,headers)
        self.store.request=hold
        docs=[{'objectID':f'row-{i}','padding':'x'*45000} for i in range(200)]
        try:
            code,raw,_=self.batch(writer,docs);self.assertEqual(code,503,raw)
            self.assertTrue(entered.wait(10),'task did not span two capped log objects')
            number=held[0]['entries'][0]['payload']['_flapjack_ha_task']['number']
            self.wait_document(follower,'row-0',docs[0])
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
