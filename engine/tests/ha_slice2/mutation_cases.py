"""HA document mutation atomicity and in-place clear proofs."""
import concurrent.futures,hashlib,json,shutil,time
from pathlib import Path
from unittest.mock import patch
from route_inventory import router_inventory,batch_action_inventory
ENGINE=Path(__file__).resolve().parents[2]
from step1_probe import api,request

class MutationCases:
    def token_deletion_event_counts(self, node, index):
        hits=api(node.base,'/2/hits?index='+index)['hits']
        return {row['hit']:row['count'] for row in hits}

    def token_deletion_event_files(self, event_root):
        self.assertTrue(event_root.name=='events' and event_root.is_dir(),
                        f'event snapshot root is missing or wrong: {event_root}')
        files={str(path.relative_to(event_root)):path.read_bytes()
               for path in sorted(event_root.rglob('*')) if path.is_file()}
        self.assertTrue(any(name.endswith('.parquet') and content for name,content in files.items()),
                        f'event snapshot has no nonempty Parquet file: {event_root}')
        return files

    def assert_token_deletion_isolation(self, before, after, foreign_index, changed_folder=None):
        operation='Apply' if changed_folder else 'Check'
        for folder,indexes in before.items():
            for index,observed in indexes.items():
                if index!=foreign_index and folder==changed_folder:
                    continue
                role='other-customer' if index==foreign_index else ('untouched-node' if changed_folder else 'pair')
                for field,label in [('events','events'),('files','event files')]:
                    self.assertEqual(after[folder][index][field],observed[field],
                                     f'valid {operation} changed {role} {label} on {folder}')

    def test_ha_partial_update_log_boundary_never_loses_previous_value(self):
        proxy=self.proxy()
        engine=self.engine(proxy=proxy,extra_env={'FLAPJACK_HA_ACK_TIMEOUT_MS':'1500'})
        self.assertEqual(self.batch(engine,[{'objectID':'A','value':'v1'}])[0],200)
        api(engine.base,'/1/indexes/docs/snapshot','POST',{})
        # Freeze slot 3 so the remaining committed backlog is cut in one pass.
        proxy.mode='interrupt'
        self.assertEqual(self.batch(engine,[{'objectID':'held','value':'pending'}])[0],503)
        self.assertTrue(any(json.loads(p['body'])['slot']==3 for p in proxy.puts))
        fillers=[{'objectID':f'filler-{i}','padding':'x'*99000} for i in range(84)]
        self.assertEqual(self.batch(engine,fillers)[0],503)
        self.wait_for_committed_sequence(86)
        rows=self.committed_rows()[2:]
        cap=8*1024*1024
        encoded=lambda row:json.dumps(row,separators=(',',':'),ensure_ascii=False).encode()
        size=2+sum(len(encoded(row)) for row in rows)+len(rows)-1
        template=json.loads(json.dumps(rows[-1]))
        template['seq']=87
        template['payload']['objectID']='filler-tail'
        template['payload']['body']={'_id':'filler-tail','padding':''}
        padding=cap-1024-size-1-len(encoded(template))
        self.assertGreater(padding,0)
        self.assertLess(padding,99000)
        self.assertEqual(self.batch(engine,[{'objectID':'filler-tail','padding':'z'*padding}])[0],503)
        self.wait_for_committed_sequence(87)
        rows=self.committed_rows()[2:]
        remaining=cap-(2+sum(len(encoded(row)) for row in rows)+len(rows)-1)
        self.assertTrue(800<=remaining<=1200,remaining)
        # A legacy delete fits; its replacement upsert does not. One upsert is
        # indivisible and must stay on the later side of this exact byte cut.
        self.assertEqual(request(engine.base+'/1/indexes/docs/A/partial','POST',
                                 {'value':'v2','padding':'y'*4096})[0],503)
        deadline=time.monotonic()+30
        while api(engine.base,'/1/indexes/docs/A')['value']!='v2':
            self.assertLess(time.monotonic(),deadline,'replacement did not commit locally')
            time.sleep(.02)
        self.wait_for_committed_sequence(self.committed_rows()[-1]['seq'])
        proxy.allow_log_through=4
        proxy.mode='normal'
        self.assertTrue(proxy.blocked_log_put.wait(30),'next log object was not held')
        journal=json.loads((self.root/'data'/'docs'/'ha-log-state.json').read_text())
        self.assertEqual(journal['cursor']['slot'],4)
        cut=self.logs()[-1]
        self.assertEqual(cut['slot'],4)
        cut_actions=[e['op_type'] for e in cut['entries'] if e['payload'].get('objectID')=='A']
        engine.process.kill();engine.process.wait()
        shutil.rmtree(self.root/'data')
        restored=self.engine('fresh')
        status,raw,_=request(restored.base+'/1/indexes/docs/A')
        if status != 200:
            self.stop_for_safety('accepted write lost', {'objectID':'A','status':status,'body':raw.decode(),'cut_actions':cut_actions})
        self.assertEqual(status,200,{'body':raw.decode(),'cut_actions':cut_actions})
        self.assertIn(json.loads(raw)['value'],('v1','v2'))
        self.measurements['partial_log_cut']={'cap_bytes':cap,'remaining_before_put':remaining,
                                        'confirmed_slot':4,'cut_actions_for_A':cut_actions,
                                        'restored_value':json.loads(raw)['value']}

    def test_ha_clear_keeps_resources_journal_and_sequence_then_replays_later_writes(self):
        writer=self.engine();follower=self.engine('follower',promote=False)
        self.assertEqual(self.batch(writer,[{'objectID':'old','marker':'before-clear'}])[0],200)
        settings=self.metadata_call(writer,'PUT','settings',{'hitsPerPage':7})
        self.wait_settings_published(writer,settings['taskID'])
        self.metadata_call(writer,'PUT','rules/r',{'objectID':'r','consequence':{}})
        self.metadata_call(writer,'PUT','synonyms/s',{'objectID':'s','type':'synonym','synonyms':['x','y']})
        before=self.metadata_view(writer)
        sequence=self.committed_rows()[-1]['seq']
        code,raw,_=request(writer.base+'/1/indexes/docs/clear','POST',{})
        self.assertEqual(code,200,raw)
        after=self.metadata_view(writer)
        self.assertEqual(after,{**before,'documents':{}})
        self.assertTrue((self.root/'data/docs/ha-log-state.json').is_file())
        self.assertGreater(self.committed_rows()[-1]['seq'],sequence)
        self.assertEqual(self.committed_rows()[-1]['op_type'],'clear_index')
        code,raw,_=self.batch(writer,[{'objectID':'new','marker':'after-clear'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        expected=self.metadata_view(writer)
        self.wait_metadata_matches(follower,expected)
        restored=self.engine('fresh',promote=False)
        self.wait_metadata_matches(restored,expected)
        self.assert_acknowledged_documents(restored,{'new':{'marker':'after-clear'}})
        self.assertNotIn('old',self.contents(restored))

    def test_ha_clear_racing_save_keeps_primary_and_follower_equal(self):
        writer=self.engine();follower=self.engine('follower',promote=False)
        code,raw,_=self.batch(writer,[{'objectID':'old','marker':'before-clear'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            clear=pool.submit(request,writer.base+'/1/indexes/docs/clear','POST',{})
            save=pool.submit(self.batch,writer,[{'objectID':'new','marker':'racing-clear'}])
            for future in [clear,save]:
                code,raw,_=future.result()
                self.assertEqual(code,200,raw)
                self.wait_settings_published(writer,json.loads(raw)['taskID'])
        expected=self.metadata_view(writer)
        self.assertNotIn('old',expected['documents'])
        self.wait_metadata_matches(follower,expected)
        fresh=self.engine('fresh',promote=False)
        self.wait_metadata_matches(fresh,expected)

    def test_ha_delete_by_query_refuses_above_match_limit_before_any_effect(self):
        self.delete_query_refuses_above_match_limit('0')

    def delete_query_refuses_above_match_limit(self, pipeline):
        writer=self.engine(extra_env={'FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES':'2',
                                     'FLAPJACK_HA_PIPELINE':pipeline})
        self.assertEqual(self.batch(writer,[{'objectID':'oak-0','brand':'oak'}])[0],200)
        settings=self.metadata_call(writer,'PUT','settings',{'attributesForFaceting':['filterOnly(brand)']})
        self.wait_settings_published(writer,settings['taskID'])
        code,raw,_=self.batch(writer,[{'objectID':'oak-1','brand':'oak'},{'objectID':'oak-2','brand':'oak'},{'objectID':'pine','brand':'pine'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        before=self.contents(writer)
        self.assertEqual(api(writer.base,'/1/indexes/docs/query','POST',{'filters':'brand:oak','hitsPerPage':0})['nbHits'],3)
        code,raw,_=request(writer.base+'/1/indexes/docs/deleteByQuery','POST',{'filters':'brand:oak'})
        self.assertEqual(code,409,raw)
        self.assertEqual(json.loads(raw)['message'],'This operation is not available on a high-availability index')
        self.assertEqual(self.contents(writer),before)
        code,raw,_=request(writer.base+'/1/indexes/docs/deleteByQuery','POST',{'filters':'brand:pine'})
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        expected={key:value for key,value in before.items() if key!='pine'}
        self.assertEqual(self.contents(writer),expected)
        fresh=self.engine('fresh',promote=False)
        self.assertEqual(self.contents(fresh),expected)

    def test_ha_new_document_mutations_refuse_follower_and_retired_without_effect(self):
        follower=self.engine(promote=False)
        # Join cold-load reconciliation and its first idle observation before
        # comparing files; neither is an effect of refused HTTP admission.
        self.wait_metadata_snapshot_ready(follower)
        comparison_deadline=time.monotonic()+10
        routes=[('POST','A/partial',{'counter':{'_operation':'Increment','value':1}}),
                ('PUT','A/partial',{'counter':2}),('POST','clear',{}),
                ('POST','deleteByQuery',{'filters':'brand:oak'})]
        for action in ['addObject','updateObject','deleteObject','delete','partialUpdateObject','partialUpdateObjectNoCreate']:
            routes.append(('POST','batch',{'requests':[{'action':action,'body':{'objectID':'A','counter':2}}]}))
        def tree():
            path=self.root/'data/docs'
            return {str(p.relative_to(path)):p.read_bytes() for p in path.rglob('*') if p.is_file()} if path.exists() else {}
        for retired in [False,True]:
            if retired:self.assertEqual(self.remove_registration(follower)[0],200)
            for method,suffix,body in routes:
                with self.subTest(retired=retired,method=method,suffix=suffix,body=body):
                    before=tree()
                    code,raw,_=request(follower.base+'/1/indexes/docs/'+suffix,method,body)
                    index_delete=suffix=='batch' and body['requests'][0]['action']=='delete'
                    self.assertEqual(code,400 if index_delete else 403 if retired else 503,raw)
                    if index_delete:
                        self.assertEqual(json.loads(raw)['message'],"Batch action 'delete' deletes an index and is not supported; use DELETE /1/indexes/{indexName}")
                    self.assertNotIn('taskID',json.loads(raw))
                    self.assertEqual(tree(),before)
                    self.assertLess(time.monotonic(),comparison_deadline,
                                    'comparison overlapped the next idle observation')
            if retired:self.assertFalse((self.root/'data/docs').exists())

    def test_ha_delete_by_match_cap_is_validated_at_startup_and_ignored_off(self):
        for number,value in enumerate(['0','-1','not-a-number']):
            with self.subTest(value=value):
                with self.assertRaisesRegex(RuntimeError,'FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES.*positive'):
                    self.engine('bad-cap-'+str(number),promote=False,extra_env={'FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES':value})
        ordinary=self.engine('cap-off',enabled=False,extra_env={'FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES':'0'})
        self.assertEqual(self.batch(ordinary,[{'objectID':'ordinary','marker':'unchanged'}])[0],200)
        self.assertEqual(self.contents(ordinary)['ordinary']['marker'],'unchanged')

    def test_ha_router_generated_mutation_closed_list(self):
     # Privileged migration has a deliberately separate ACL absent from ordinary
     # admin credentials. Seed that permission only in this disposable test store.
     analytics_env={'FLAPJACK_ANALYTICS_ENABLED':'1','FLAPJACK_ANALYTICS_FLUSH_INTERVAL':'3600'}
     customer_prefix='0123456789abcdef0123456789abcdef_'
     event_index=customer_prefix+'closed-list'
     foreign_index='f'*32+'_closed-list'
     event_indexes=[event_index,foreign_index]
     def seed_events_and_session(node):
      for index in event_indexes:
       self.assertEqual(api(node.base,'/1/indexes','POST',{'uid':index})['uid'],index)
       events=[{'eventType':'click','eventName':name,'index':index,
                'userToken':token,'objectIDs':[name],'positions':[1]} for name,token in
               [('target-event','delete-me'),('second-target-event','delete-other'),('neighbor-event','keep-me')]]
       code,raw,_=request(node.base+'/1/events','POST',{'events':events})
       self.assertEqual(code,200,raw)
      self.assertEqual(api(node.base,'/2/analytics/flush','POST',{})['status'],'ok')
      code,raw,headers=request(node.base+'/1/dashboard/session','POST',{'apiKey':node._auth_headers['X-Algolia-API-Key']})
      self.assertEqual(code,200,raw)
      return {name.lower():value for name,value in headers.items()}['set-cookie'].split(';',1)[0]
     bootstrap=self.engine(enabled=False,extra_env=analytics_env)
     code,raw,_=request(bootstrap.base+'/1/keys','POST',{'acl':['search']})
     self.assertEqual(code,200)
     parent_key=json.loads(raw)['key']
     cookies={'data':seed_events_and_session(bootstrap)}
     bootstrap.close()
     other_bootstrap=self.engine('follower',enabled=False,extra_env=analytics_env)
     cookies['follower']=seed_events_and_session(other_bootstrap)
     other_bootstrap.close()
     keys_path=self.root/'data/keys.json';keys=json.loads(keys_path.read_text())
     admin=next(key for key in keys['keys'] if key['description']=='Admin API Key')
     admin['acl'].append('privateMigration');keys_path.write_text(json.dumps(keys))
     engine=self.engine(extra_env=analytics_env);follower=self.engine('follower',promote=False,extra_env=analytics_env)
     rows=router_inventory(ENGINE);statuses={};engine_controls={}
     code,raw,_=self.batch(engine,[{'objectID':'key-read-proof','marker':'present'}])
     self.assertEqual(code,200,raw)
     self.wait_settings_published(engine,json.loads(raw)['taskID'])
     self.wait_metadata_matches(follower,self.metadata_view(engine))
     before=self.logs(include_takeovers=True)
     # Derivation is a read: it returns a usable restricted key without adding
     # a stored key or an HA index row. Exercise it instead of only skipping it.
     stored_keys=keys_path.read_bytes()
     code,raw,_=request(engine.base+'/1/keys/generateSecuredApiKey','POST',
                        {'parentApiKey':parent_key,'restrictions':{'restrictIndices':['docs']}})
     self.assertEqual(code,200)
     derived_key=json.loads(raw)['securedApiKey']
     code,raw,_=request(engine.base+'/1/indexes/docs/query',headers={'X-Algolia-API-Key':derived_key})
     self.assertEqual(code,200)
     self.assertEqual(json.loads(raw)['hits'][0]['objectID'],'key-read-proof')
     self.assertTrue(keys_path.read_bytes()==stored_keys,'derivation must not change stored keys')
     self.assertEqual((READS|CONTROL|LOGGED)-set(rows),set(), 'declared closed-list routes must remain mounted')
     def event_counts(node,index=event_index):
      return self.token_deletion_event_counts(node,index)
     def pair_logs():
      return {'remote':{tenant:self.logs(tenant,include_takeovers=True) for tenant in self.identities},
              'local':{folder:{str(path.relative_to(self.root/folder)):path.read_bytes()
                       for tenant in [*self.identities,*event_indexes]
                       for path in sorted((self.root/folder/tenant/'oplog').glob('segment_*.jsonl'))}
                       for folder in ['data','follower']}}
     def event_files(parked_scope=None):
      return {folder:{index:self.token_deletion_event_files(
                            (self.root/folder/'analytics'/'_fj_index_deletion_quarantine'/index/'events')
                            if (folder,index)==parked_scope else self.root/folder/'analytics'/index/'events')
                      for index in event_indexes}
              for folder in ['data','follower']}
     def event_snapshot(parked_scope=None):
      files=event_files(parked_scope)
      return {folder:{index:{'events':event_counts(node,index),'files':files[folder][index]} for index in event_indexes}
              for folder,node in [('data',engine),('follower',follower)]}
     for node in [engine,follower]:
      for index in event_indexes:
       self.assertEqual(event_counts(node,index),{'target-event':1,'second-target-event':1,'neighbor-event':1})
     for method,path in rows:
      if (method,path)==('POST','/internal/user-token-deletion'):
       log_before=pair_logs()
       for node,token,deleted_event in [(engine,'delete-me','target-event'),(follower,'delete-other','second-target-event')]:
        with self.subTest(method=method,path=path,node=node.base):
         counts_before=[event_counts(copy) for copy in [engine,follower]]
         files_before=event_files()
         folder='data' if node is engine else 'follower'
         session_headers={name:value for name,value in node._auth_headers.items() if name.lower()!='x-algolia-api-key'}
         session_headers['Cookie']=cookies[folder]
         with patch.dict(node._auth_headers,session_headers,clear=True):
          self.assertEqual(api(node.base,'/1/indexes/docs/key-read-proof')['objectID'],'key-read-proof')
          for body in [{'operation':'check','customerPrefix':customer_prefix},
                       {'operation':'apply','customerPrefix':customer_prefix,'deletion':{'userToken':'delete-me','indexes':[event_index],'cutoffMs':int(time.time()*1000)}}]:
           code,raw,_=request(node.base+path,method,body)
           self.assertEqual(code,403,raw)
           self.assertEqual(json.loads(raw),{'message':'Invalid Application-ID or API key','status':403})
         self.assertEqual([event_counts(copy) for copy in [engine,follower]],counts_before,'dashboard refusal changed events')
         self.assertEqual(event_files(),files_before,'dashboard refusal changed event files')
         wrong={'operation':'apply','customerPrefix':'f'*32+'_',
                'deletion':{'userToken':'delete-me','indexes':[event_index],'cutoffMs':int(time.time()*1000)}}
         code,raw,_=request(node.base+path,method,wrong)
         self.assertEqual(code,400,raw)
         self.assertEqual(json.loads(raw),{'message':'Every index must start with customerPrefix','status':400})
         self.assertEqual([event_counts(copy) for copy in [engine,follower]],counts_before,'wrong prefix changed events')
         self.assertEqual(event_files(),files_before,'wrong prefix changed event files')
         # Model a named lifecycle quarantine and restore it even after an assertion failure.
         live=self.root/folder/'analytics'/event_index
         parked=live.parent/'_fj_index_deletion_quarantine'/event_index
         parked.parent.mkdir(parents=True,exist_ok=True)
         live.rename(parked)
         def parked_files():
          return {str(p.relative_to(parked)):hashlib.sha256(p.read_bytes()).hexdigest() for p in parked.rglob('*') if p.is_file()}
         try:
          parked_before=parked_files()
          self.assertTrue(parked_before,'parked refusal needs real event files')
          before_discovery=event_snapshot((folder,event_index))
          discovery=api(node.base,path,method,{'operation':'check','customerPrefix':customer_prefix})
          self.assert_token_deletion_isolation(before_discovery,event_snapshot((folder,event_index)),foreign_index)
          self.assertEqual(discovery['indexes'],[event_index])
          code,raw,_=request(node.base+path,method,{'operation':'apply','customerPrefix':customer_prefix,
                       'deletion':{'userToken':'delete-me','indexes':[event_index],'cutoffMs':discovery['serverTimeMs']}})
          self.assertEqual(code,503,raw)
          self.assertEqual(json.loads(raw),{'message':'Parked event data is awaiting index deletion cleanup. Repeat the request.','status':503})
          self.assertEqual(parked_files(),parked_before,'parked refusal changed lifecycle-owned files')
          self.assertEqual(pair_logs(),log_before,'parked refusal appended an HA row')
         finally:
          parked.rename(live)
         self.assertEqual([event_counts(copy) for copy in [engine,follower]],counts_before,'parked refusal erased events')
         self.assertEqual(event_files(),files_before,'parked refusal changed restored event files')
         before_check=event_snapshot()
         checked=api(node.base,path,method,{'operation':'check','customerPrefix':customer_prefix})
         self.assert_token_deletion_isolation(before_check,event_snapshot(),foreign_index)
         self.assertEqual(checked['protocol'],1)
         self.assertEqual(checked['indexes'],[event_index])
         self.assertEqual(checked['scope'],'indexes')
         self.assertEqual(checked['receiptTimeField'],'received_at_ms')
         self.assertEqual(checked['missingReceipt'],'delete')
         self.assertEqual(checked['profileDeletion'],'unsupportedSharedProfile')
         self.assertGreater(checked['serverTimeMs'],0)
         before_apply=event_snapshot()
         applied=api(node.base,path,method,{'operation':'apply','customerPrefix':customer_prefix,
                   'deletion':{'userToken':token,'indexes':checked['indexes'],'cutoffMs':checked['serverTimeMs']}})
         self.assertEqual(applied,{'protocol':1,'applied':True,'cutoffMs':checked['serverTimeMs']})
         after_apply=event_snapshot()
         self.assert_token_deletion_isolation(before_apply,after_apply,foreign_index,folder)
         expected_counts=dict(before_apply[folder][event_index]['events'])
         del expected_counts[deleted_event]
         self.assertEqual(after_apply[folder][event_index]['events'],expected_counts,'valid Apply did not delete only the selected token')
         self.assertEqual(pair_logs(),log_before,'internal Check/Apply or wrong prefix appended an HA row on the pair')
       engine_controls[method+' '+path]=200
       continue
      if (method,path) in SETTLE_CONTROLS:
       with self.subTest(method=method,path=path):
        code,raw,_=request(engine.base+concrete(path),method,{})
        self.assertEqual(code,200,raw)
        self.wait_settings_published(engine,json.loads(raw)['taskID'])
        engine_controls[method+' '+path]=code
       continue
      if (method,path) in FENCE_CONTROLS:
       with self.subTest(method=method,path=path):
        body={'transactionId':'closed-list-engine-control'}
        try:
         if path.endswith('/release'):
          self.assertEqual(request(engine.base+'/internal/release-write-fence/acquire','POST',body)[0],200)
         code,raw,_=request(engine.base+path,method,body)
         self.assertEqual(code,200,raw)
         engine_controls[method+' '+path]=code
         self.assertEqual(api(engine.base,'/internal/release-write-fence/status')['active'],path.endswith('/acquire'))
        finally:
         code,raw,_=request(engine.base+'/internal/release-write-fence/release','POST',body)
         self.assertEqual(code,200,raw)
       continue
      if method in ['GET','HEAD','OPTIONS'] or (method,path) in READS|CONTROL|LOGGED:continue
      with self.subTest(method=method,path=path):
       body = {'operation':'copy','destination':'second'} if path == '/1/indexes/:indexName/operation' else (None if method=='DELETE' else {})
       code,raw,_=request(engine.base+concrete(path),method,body)
       statuses[method+' '+path]=code
       self.assertEqual(code,409,raw)
       self.assertEqual(json.loads(raw)['message'],'This operation is not available on a high-availability index')
     self.assertEqual(set(engine_controls),{method+' '+path for method,path in FENCE_CONTROLS|SETTLE_CONTROLS}|{'POST /internal/user-token-deletion'})
     self.assertEqual(self.logs(include_takeovers=True),before,'engine controls and refused routes must not append index rows')
     self.assertEqual(self.batch(engine,[{'objectID':'after-engine-controls','marker':'writable'}])[0],200)
     self.measurements['router_closed_list']={'route_method_pairs':len(rows),'refusals_checked':len(statuses),'statuses':statuses,'engine_controls':engine_controls,'batch_actions':batch_action_inventory(ENGINE)}

    def test_ha_batch_generated_action_closed_list(self):
        engine=self.engine();statuses={}
        logged={'addObject','updateObject','deleteObject','partialUpdateObject','partialUpdateObjectNoCreate'}
        for action in [*batch_action_inventory(ENGINE),'delete','unknown-future-action']:
            with self.subTest(action=action):
                seeded=self.batch(engine,[{'objectID':'one','counter':1}])
                self.assertEqual(seeded[0],200)
                self.wait_settings_published(engine,json.loads(seeded[1])['taskID'])
                body={'objectID':'one','counter':2}
                if action.startswith('partialUpdate'):body['counter']={'_operation':'Increment','value':1}
                code,raw,_=request(engine.base+'/1/indexes/docs/batch','POST',{'requests':[{'action':action,'body':body}]})
                statuses[action]=code
                self.assertEqual(code,400 if action=='delete' else 200 if action in logged else 409,raw)
                if action in logged:self.wait_settings_published(engine,json.loads(raw)['taskID'])
                actual=self.contents(engine)
                if action not in logged:
                    expected="Batch action 'delete' deletes an index and is not supported; use DELETE /1/indexes/{indexName}" if action=='delete' else 'This operation is not available on a high-availability index'
                    self.assertEqual(json.loads(raw)['message'],expected)
                    self.assertNotIn('taskID',json.loads(raw))
                    self.assertEqual(actual['one']['counter'],1)
                elif action=='deleteObject':self.assertNotIn('one',actual)
                else:self.assert_acknowledged_documents(engine,{'one':{'counter':2}})
        self.measurements['batch_closed_list']={'statuses':statuses,'actions':len(statuses)}
        self.restore_equals_primary(engine)

    def test_ha_partial_increment_logs_resolved_document_and_replays_without_incrementing_again(self):
        writer=self.engine();follower=self.engine('follower',promote=False)
        self.assertEqual(self.batch(writer,[{'objectID':'one','counter':1}])[0],200)
        code,raw,_=request(writer.base+'/1/indexes/docs/one/partial','POST',{'counter':{'_operation':'Increment','value':1}})
        self.assertEqual(code,200,raw)
        code,raw,_=request(writer.base+'/1/indexes/docs/one/partial','PUT',{'marker':'put-partial'})
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        expected=self.metadata_view(writer)
        self.assertEqual(expected['documents']['one']['counter'],2)
        self.assertEqual(expected['documents']['one']['marker'],'put-partial')
        rows=[row for obj in self.logs() for row in obj['entries'] if row['payload'].get('objectID')=='one']
        self.assertEqual([row['op_type'] for row in rows],['upsert','upsert','upsert'])
        self.assertEqual(rows[-1]['payload']['body']['counter'],2)
        self.wait_metadata_matches(follower,expected)
        fresh=self.engine('fresh',promote=False)
        self.wait_metadata_matches(fresh,expected)
        self.assert_acknowledged_documents(fresh,{'one':{'counter':2}})
        fresh.close()
        restarted=self.engine('fresh',promote=False)
        self.assert_acknowledged_documents(restarted,{'one':{'counter':2}})
        self.measurements['resolved_partial_replay']={'counter':2,'upsert_rows':3,'post_and_put_partial':True,'existing_follower':True,'fresh_restore_and_same_disk_restart':True}

# Reads with POST are explicitly listed from the public/API contract, not inferred
# from the middleware being tested. Any new route defaults to refusal.
READS={
 ('POST','/1/keys/generateSecuredApiKey'),
 ('POST','/1/algolia-list-indexes'),('POST','/1/dictionaries/:dictionaryName/search'),
 ('POST','/1/indexes/:_wildcard/recommendations'),('POST','/1/indexes/:indexName/:model/recommend/rules/search'),
 ('POST','/1/indexes/:indexName/browse'),('POST','/1/indexes/:indexName/chat'),
 ('POST','/1/indexes/:indexName/facets/:facetName/query'),('POST','/1/indexes/:indexName/facets/:facetName/searchForFacetValues'),
 ('POST','/1/indexes/:indexName/objects'),('POST','/1/indexes/:indexName/queries'),('POST','/1/indexes/:indexName/query'),
 ('POST','/1/indexes/:indexName/rules/search'),('POST','/1/indexes/:indexName/synonyms/search'),
 ('POST','/2/abtests/estimate'),('POST','/internal/indexes/:indexName/count'),('POST','/internal/application-configuration/prepare'),
}
for provider in ['algolia','meilisearch','typesense']:
 for suffix in ['preview','list-indexes']:READS.add(('POST',f'/1/migrations/{provider}/{suffix}'))
FENCE_CONTROLS={('POST','/internal/release-write-fence/acquire'),('POST','/internal/release-write-fence/release')}
SETTLE_CONTROLS={('POST','/internal/ha/settle/:index')}
CONTROL=FENCE_CONTROLS|SETTLE_CONTROLS|{('POST','/internal/ha/indexes'),('DELETE','/internal/ha/indexes'),('POST','/internal/ha/promote'),('POST','/internal/ha/replace'),('POST','/internal/ha/replace/start'),('PUT','/internal/application-configuration'),('POST','/1/indexes/:indexName/snapshot')}
LOGGED={('POST','/1/indexes/:indexName'),('POST','/1/indexes/:indexName/batch'),('PUT','/1/indexes/:indexName/:objectID'),('DELETE','/1/indexes/:indexName/:objectID')}
for method in ['POST','PUT']:LOGGED.update([(method,'/1/indexes/:indexName/settings'),(method,'/1/indexes/:indexName/:objectID/partial')])
LOGGED.update([('POST','/1/indexes/:indexName/clear'),('POST','/1/indexes/:indexName/deleteByQuery')])
for resource in ['rules','synonyms']:
 LOGGED.update([(method,f'/1/indexes/:indexName/{resource}/:objectID') for method in ['PUT','DELETE']])
 LOGGED.update([('POST',f'/1/indexes/:indexName/{resource}/{suffix}') for suffix in ['batch','clear']])
def concrete(path):
 return '/'.join('docs' if part in [':index',':indexName',':_wildcard'] else 'probe' if part.startswith(':') else part for part in path.split('/'))
