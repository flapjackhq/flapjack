"""Local follow-up regressions; no cloud transport."""
import concurrent.futures
import itertools
import os
import shutil
import psutil
import json
import time
from review_proof import ReviewProof
from large import wait_for_published
from step1_probe import api, request

class RevisionProof(ReviewProof):
    def committed_rows(self, folder='data'):
        rows=[]
        for path in sorted((self.root/folder/'docs'/'oplog').glob('segment_*.jsonl')):
            rows.extend(json.loads(line) for line in path.read_text().splitlines() if line)
        return rows

    def wait_for_committed_sequence(self, sequence):
        deadline=time.monotonic()+30
        path=self.root/'data'/'docs'/'committed_seq'
        while not path.exists() or int(path.read_text())<sequence:
            self.assertLess(time.monotonic(),deadline,'backlog did not commit')
            time.sleep(.02)

    def test_revision_put_log_boundary_never_loses_previous_value(self):
        proxy=self.proxy()
        engine=self.engine(proxy=proxy,extra_env={'FLAPJACK_HA_ACK_TIMEOUT_MS':'1500'})
        status,raw,_=self.batch(engine,[{'objectID':'A','value':'v1'}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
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
        self.assertEqual(request(engine.base+'/1/indexes/docs/A','PUT',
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
        self.assertEqual(status,200,{'body':raw.decode(),'cut_actions':cut_actions})
        self.assertIn(json.loads(raw)['value'],('v1','v2'))
        self.measurements['put_log_cut']={'cap_bytes':cap,'remaining_before_put':remaining,
                                        'confirmed_slot':4,'cut_actions_for_A':cut_actions,
                                        'restored_value':json.loads(raw)['value']}

    def unconfigured_identity_preserves_history(self, route):
        identities={**self.identities,'later':'later-history'}
        config={'FLAPJACK_HA_INDEX_IDENTITIES':json.dumps(identities)}
        seed=self.engine('history-source',extra_env=config)
        status,raw,_=self.batch(seed,[{'objectID':'history','value':'retained'}],tenant='later')
        self.assertEqual(status,200,raw)
        wait_for_published(seed.base,json.loads(raw)['taskID'],tenant='later',timeout=15)
        api(seed.base,'/1/indexes/later/snapshot','POST',{})
        seed.close()
        engine=self.engine()
        self.assertFalse((self.root/'data'/'later').exists())
        if route=='put':
            status,_,_=request(engine.base+'/1/indexes/later/attempt','PUT',{'value':'refused'})
        elif route=='post':
            status,_,_=request(engine.base+'/1/indexes/later','POST',{'objectID':'attempt','value':'refused'})
        else:
            status,_,_=self.batch(engine,[{'objectID':'attempt','value':'refused'}],tenant='later')
        self.assertEqual(status,403)
        self.assertFalse((self.root/'data'/'later').exists(),'refusal created a tenant tree')
        engine.close()
        restored=self.engine(extra_env=config)
        self.assertEqual(api(restored.base,'/1/indexes/later/history')['value'],'retained')
        self.assertEqual(request(restored.base+'/1/indexes/later/attempt')[0],404)

    def test_revision_unconfigured_put_has_no_directory_and_later_restores(self):
        self.unconfigured_identity_preserves_history('put')

    def test_revision_unconfigured_batch_has_no_directory_and_later_restores(self):
        self.unconfigured_identity_preserves_history('batch')

    def test_revision_unconfigured_post_has_no_directory_and_later_restores(self):
        self.unconfigured_identity_preserves_history('post')

    def restart_with_unterminated_tail(self, kind):
        config={'FLAPJACK_HA_ACK_TIMEOUT_MS':'1500'}
        engine=self.engine(extra_env=config)
        status,raw,_=self.batch(engine,[{'objectID':'before','value':'retained'}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
        row=self.committed_rows()[-1]
        engine.process.kill();engine.process.wait()
        row['seq']+=1
        wire=json.dumps(row,separators=(',',':')).encode()
        segment=sorted((self.root/'data'/'docs'/'oplog').glob('segment_*.jsonl'))[-1]
        if kind=='complete':
            with segment.open('r+b') as file:
                file.truncate(file.seek(0,os.SEEK_END)-1);file.flush();os.fsync(file.fileno())
            json.loads(segment.read_bytes().splitlines()[-1])
        else:
            fragment=wire[:len(wire)//2] if kind=='json-prefix' else b'{"seq":2,"payload":"\xe2\x82'
            with segment.open('ab') as file:
                file.write(fragment);file.flush();os.fsync(file.fileno())
            with self.assertRaises((json.JSONDecodeError,UnicodeDecodeError)):
                json.loads(segment.read_bytes().splitlines()[-1])
        restarted=self.engine(extra_env=config)
        status,raw,_=self.batch(restarted,[{'objectID':'after','value':'whole'}])
        self.assertEqual(status,200,raw.decode())
        wait_for_published(restarted.base,json.loads(raw)['taskID'],timeout=15)
        self.assertEqual(api(restarted.base,'/1/indexes/docs/before')['value'],'retained')
        self.assertEqual(api(restarted.base,'/1/indexes/docs/after')['value'],'whole')
        self.restore_equals_primary(restarted)

    def test_revision_half_written_oplog_tail_restarts_and_accepts_writes(self):
        self.restart_with_unterminated_tail('json-prefix')

    def test_revision_utf8_torn_oplog_tail_restarts_and_accepts_writes(self):
        self.restart_with_unterminated_tail('utf8-prefix')

    def test_revision_complete_oplog_row_without_newline_restarts(self):
        self.restart_with_unterminated_tail('complete')

    def test_revision_complete_corrupt_oplog_line_stays_fail_closed(self):
        config={'FLAPJACK_HA_ACK_TIMEOUT_MS':'1500'}
        engine=self.engine(extra_env=config)
        status,raw,_=self.batch(engine,[{'objectID':'before','value':'retained'}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
        engine.process.kill();engine.process.wait()
        segment=sorted((self.root/'data'/'docs'/'oplog').glob('segment_*.jsonl'))[-1]
        with segment.open('ab') as file:
            file.write(b'{"broken":\n');file.flush();os.fsync(file.fileno())
        corrupt_bytes=segment.read_bytes()
        restarted=self.engine(extra_env=config)
        self.assertEqual(self.batch(restarted,[{'objectID':'unconfirmed'}])[0],503)
        code,raw,headers=request(restarted.base+'/1/indexes/docs/before')
        self.assertEqual(code,503,raw)
        self.assertIn('retry-after',{key.lower():value for key,value in headers.items()})
        self.assertEqual(segment.read_bytes()[:len(corrupt_bytes)],corrupt_bytes,
                         'a complete corrupt prefix was repaired or discarded by the attempted write')
        self.assertFalse(any(e['payload'].get('objectID')=='unconfirmed'
                             for obj in self.logs() for e in obj['entries']))
        restarted.process.kill();restarted.process.wait()
        shutil.rmtree(self.root/'data')
        fresh=self.engine('corrupt-line-restore')
        self.assertEqual(api(fresh.base,'/1/indexes/docs/before')['value'],'retained')
        self.assertEqual(request(fresh.base+'/1/indexes/docs/unconfirmed')[0],404)

    def test_revision_tail_repair_does_not_touch_an_index_without_ha_journal(self):
        ordinary=self.engine(enabled=False)
        status,raw,_=self.batch(ordinary,[{'objectID':'before','value':'ordinary'}],tenant='ordinary')
        self.assertEqual(status,200,raw)
        wait_for_published(ordinary.base,json.loads(raw)['taskID'],tenant='ordinary',timeout=15)
        ordinary.process.kill();ordinary.process.wait()
        segment=sorted((self.root/'data'/'ordinary'/'oplog').glob('segment_*.jsonl'))[-1]
        with segment.open('ab') as file:
            file.write(b'{"seq":2');file.flush();os.fsync(file.fileno())
        before=segment.read_bytes()
        engine=self.engine()
        self.assertEqual(api(engine.base,'/1/indexes/ordinary/before')['value'],'ordinary')
        self.assertEqual(segment.read_bytes(),before,'HA repair touched an index with no HA journal')

    def test_revision_supported_admissions_have_one_row_per_document(self):
        engine=self.engine()
        scenarios=[
            ('/1/indexes/docs','POST',{'objectID':'A','value':'v1'}, {'A':'upsert'}),
            ('/1/indexes/docs/A','PUT',{'value':'v2'}, {'A':'upsert'}),
            ('/1/indexes/docs/batch','POST',{'requests':[
                {'action':'addObject','body':{'objectID':'A','value':'intermediate'}},
                {'action':'deleteObject','body':{'objectID':'A'}},
                {'action':'updateObject','body':{'objectID':'A','value':'final'}},
                {'action':'deleteObject','body':{'objectID':'B'}},
                {'action':'addObject','body':{'objectID':'C','value':'new'}}]},
                {'A':'upsert','B':'delete','C':'upsert'}),
            ('/1/indexes/docs/batch','POST',{'documents':[{'objectID':'A','value':'legacy'}]}, {'A':'upsert'}),
            ('/1/indexes/docs/batch','POST',{'objectID':'A','value':'single'}, {'A':'upsert'}),
            ('/1/indexes/docs/A','DELETE',None, {'A':'delete'}),
        ]
        for path,method,body,expected in scenarios:
            with self.subTest(path=path,method=method):
                before=len(self.committed_rows())
                status,raw,_=request(engine.base+path,method,body)
                expected_status=201 if path=='/1/indexes/docs' and method=='POST' else 200
                self.assertEqual(status,expected_status,raw.decode())
                wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
                rows=self.committed_rows()[before:]
                if engine.ha_pipeline_for_tests and 'requests' in (body or {}):
                    ordered=[(action['body']['objectID'],
                              'delete' if action['action']=='deleteObject' else 'upsert')
                             for action in body['requests']]
                    self.assertEqual([(row['payload']['objectID'],row['op_type']) for row in rows],ordered,
                                     'pipeline keeps every raw action in request order')
                    frames=[row['payload']['_flapjack_ha_task'] for row in rows]
                    self.assertEqual(frames,[{'number':json.loads(raw)['taskID'],'ordinal':n,
                                             'total':len(ordered),'eligible':True} for n in range(len(ordered))])
                else:
                    self.assertEqual(len(rows),len(expected),'one final row per document in a request')
                    self.assertEqual({r['payload']['objectID']:r['op_type'] for r in rows},expected)
        before=len(self.committed_rows())
        status,raw,_=request(engine.base+'/1/indexes/docs','POST',{'value':'anonymous'})
        self.assertEqual(status,201,raw.decode())
        wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
        generated=json.loads(raw)['objectID']
        rows=self.committed_rows()[before:]
        self.assertEqual([(r['payload']['objectID'],r['op_type']) for r in rows],[(generated,'upsert')])
        before=len(self.committed_rows())
        status,raw,_=self.batch(engine,[{'value':'same anonymous body'}]*2)
        self.assertEqual(status,200,raw.decode())
        wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
        generated=json.loads(raw)['objectIDs']
        self.assertEqual(len(set(generated)),2)
        rows=self.committed_rows()[before:]
        self.assertEqual(len(rows),2)
        self.assertEqual({r['payload']['objectID']:r['op_type'] for r in rows},
                         {oid:'upsert' for oid in generated})

    def test_revision_empty_ha_flag_is_off(self):
        for name,value in [('unset',None),('zero','0'),('empty','')]:
            with self.subTest(value=value):
                engine=self.engine(name,enabled=False,extra_env={'FLAPJACK_HA_S3_LOG':value})
                self.assertFalse((self.root/name/'docs').exists())
                status,raw,_=self.batch(engine,[{'objectID':'ordinary','value':'off'}])
                self.assertEqual(status,200,raw)
                wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
                engine.close()

    def test_revision_non_binary_ha_flags_refuse_startup(self):
        for number,value in enumerate(['2','true','false',' ','00','01','-1']):
            with self.subTest(value=value):
                with self.assertRaisesRegex(RuntimeError,'FLAPJACK_HA_S3_LOG must be 0 or 1'):
                    self.engine(f'invalid-{number}',extra_env={'FLAPJACK_HA_S3_LOG':value})

    def test_revision_private_preflight_runs_before_ha_admission(self):
        for enabled in (False, True):
            with self.subTest(ha=enabled):
                proxy=self.proxy()
                engine=self.engine('data' if enabled else 'flag-off',proxy=proxy,enabled=enabled)
                status,raw,_=self.batch(engine,[{'objectID':'one','marker':'keep'}])
                self.assertEqual(status,200,raw)
                wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
                before=api(engine.base,'/internal/ops?tenant_id=docs&since_seq=0')
                puts=len(proxy.puts)
                proxy.mode='interrupt'
                status,raw,_=request(engine.base+'/1/indexes/docs/one','PUT',{'text':'x'*120000})
                self.assertEqual(status,400)
                self.assertNotIn('taskID',json.loads(raw))
                # The private preflight must win over HA's refusal of clear.
                status,raw,_=request(engine.base+'/1/indexes/docs/batch','POST',{'requests':[
                    {'action':'clear'},
                    {'action':'addObject','body':{'objectID':'oversized','text':'x'*120000}}]})
                self.assertEqual(status,400)
                self.assertIn('position 1',json.loads(raw)['message'])
                self.assertNotIn('taskID',json.loads(raw))
                self.assertEqual(api(engine.base,'/1/indexes/docs/one')['marker'],'keep')
                self.assertEqual(api(engine.base,'/internal/ops?tenant_id=docs&since_seq=0'),before)
                self.assertEqual(len(proxy.puts),puts)
                proxy.mode='normal'

    def test_revision_encrypted_key_refused_at_startup(self):
        key=self.root/'snapshot-test-key'
        key.write_bytes(bytes(32));key.chmod(0o600)
        with self.assertRaisesRegex(RuntimeError,'FJSNAPE1'):
            self.engine(extra_env={'FLAPJACK_SNAPSHOT_KEY_FILE':str(key)})

    def test_revision_duplicate_saves_with_delete_every_order(self):
        engine=self.engine()
        expected_contents={}
        for n,order in enumerate(itertools.permutations(range(3))):
            oid=f'order-{n}'
            operations=[{'action':'addObject','body':{'objectID':oid,'x':1}},
                        {'action':'addObject','body':{'objectID':oid,'x':2}},
                        {'action':'deleteObject','body':{'objectID':oid}}]
            status,raw,_=request(engine.base+'/1/indexes/docs/batch','POST',{'requests':[operations[i] for i in order]})
            self.assertEqual(status,200,raw)
            wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
            if order[-1] == 2:
                self.assertEqual(request(engine.base+f'/1/indexes/docs/{oid}')[0],404)
            else:
                expected=operations[order[-1]]['body']['x']
                expected_contents[oid]={'objectID':oid,'x':expected}
                self.assertEqual(api(engine.base,f'/1/indexes/docs/{oid}')['x'],expected)
            self.assertEqual(self.contents(engine),expected_contents)
        self.restore_equals_primary(engine)

    def test_revision_flag_off_last_delete_wins(self):
        engine=self.engine(enabled=False)
        api(engine.base,'/1/indexes/docs/batch','POST',{'requests':[
            {'action':'addObject','body':{'objectID':'same','x':1}},
            {'action':'addObject','body':{'objectID':'same','x':2}},
            {'action':'deleteObject','body':{'objectID':'same'}}]})
        self.assertEqual(self.contents(engine),{})

    def test_revision_virtual_replicas_refused_at_startup(self):
        engine=self.engine()
        status,raw,_=self.batch(engine,[{'objectID':'one'}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
        status,raw,_=self.batch(engine,[{'objectID':'healthy-before','marker':'kept'}],tenant='second')
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='second',timeout=15)
        code, raw, _ = request(engine.base+'/1/indexes/docs/settings','PUT',{'replicas':['virtual(docs_replica)']})
        self.assertEqual(code, 409, raw)
        self.assertEqual(json.loads(raw)['message'], 'This operation is not available on a high-availability index')
        self.assertFalse((self.root/'data/docs_replica').exists())
        engine.close()
        engine=self.engine(enabled=False)
        settings=api(engine.base,'/1/indexes/docs/settings','PUT',{'replicas':['virtual(docs_replica)']})
        deadline=time.monotonic()+30
        while api(engine.base,f'/1/indexes/docs/task/{settings["taskID"]}')['status']!='published':
            self.assertLess(time.monotonic(),deadline,'replica settings did not publish')
            time.sleep(.02)
        self.assertEqual(api(engine.base,'/1/indexes/docs/settings')['replicas'],['virtual(docs_replica)'])
        engine.close()
        # Ordinary mode leaves its derived copy in place across the HA restart.
        derived=self.root/'data/docs_replica'
        self.assertTrue(derived.is_dir())
        derived_before={str(path.relative_to(derived)):path.read_bytes() for path in derived.rglob('*') if path.is_file()}
        file=self.root/'data/docs/settings.json'; before=file.read_bytes()
        resumed=self.engine(promote=False)
        state=api(resumed.base,'/internal/ha/status?tenant_id=docs')
        self.assertEqual(state['state'],'needs_rebuild',state)
        self.assertFalse(state['writable'],state)
        self.assertIn('HA replica',state['held'])
        self.assertEqual(self.batch(resumed,[{'objectID':'must-refuse'}])[0],503)
        self.assertEqual(file.read_bytes(),before,'held virtual settings must not be rewritten')
        self.assertTrue(derived.is_dir())
        self.assertEqual({str(path.relative_to(derived)):path.read_bytes() for path in derived.rglob('*') if path.is_file()},derived_before)
        code,raw,_=request(resumed.base+'/1/indexes/second/healthy-before')
        if code==404 or code==200 and json.loads(raw).get('marker')!='kept':
            if hasattr(self,'stop_for_safety'):
                self.stop_for_safety('accepted write lost',{'tenant':'second','objectID':'healthy-before'})
        self.assertEqual(code,200,raw)
        self.assertEqual(json.loads(raw)['marker'],'kept')
        status,raw,_=self.batch(resumed,[{'objectID':'healthy-after','marker':'writable'}],tenant='second')
        self.assertEqual(status,200,raw)
        wait_for_published(resumed.base,json.loads(raw)['taskID'],tenant='second',timeout=15)
        self.assertEqual(api(resumed.base,'/1/indexes/second/healthy-after')['marker'],'writable')

    def test_revision_restore_survives_further_restart_and_writes(self):
        engine=self.engine()
        status,raw,_=self.batch(engine,[{'objectID':'one','x':1}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
        api(engine.base,'/1/indexes/docs/snapshot','POST',{})
        status,raw,_=self.batch(engine,[{'objectID':'two','x':2}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
        self.restore_equals_primary(engine)
        restored=self.engines[-1]
        status,raw,_=self.batch(restored,[{'objectID':'after-restore','x':3}])
        self.assertEqual(status,200,raw)
        wait_for_published(restored.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
        restored.close()
        restarted=self.engine('fresh')
        self.assertEqual(api(restarted.base,'/1/indexes/docs/after-restore')['x'],3)
        status,raw,_=self.batch(restarted,[{'objectID':'after-restart','x':4}])
        self.assertEqual(status,200,raw)
        wait_for_published(restarted.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
        self.assertEqual(len(self.contents(restarted)),4)

    def test_revision_crash_restore_cleans_only_owned_leftovers(self):
        engine=self.engine()
        status,raw,_=self.batch(engine,[{'objectID':'one','x':1}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],timeout=15)
        api(engine.base,'/1/indexes/docs/snapshot','POST',{})
        expected=self.contents(engine)
        engine.close()
        shutil.rmtree(self.root/'data')
        proxy=self.proxy();proxy.download_release.clear()
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending=pool.submit(self.engine,'data',proxy)
            self.assertTrue(proxy.download_reached.wait(30),'restore download not reached')
            data=self.root/'data'
            leftovers=list(data.glob('.tmp-ha-*'))
            self.assertTrue(any(p.name.startswith('.tmp-ha-download-') for p in leftovers))
            for p in psutil.process_iter(['cmdline']):
                args=p.info['cmdline'] or []
                if '--data-dir' in args and str(data) in args: p.kill();p.wait(timeout=10)
            with self.assertRaises(RuntimeError): pending.result(timeout=15)
        proxy.download_release.set()
        self.assertTrue(all(p.exists() for p in leftovers),'kill must leave residue')
        abandoned_tree=data/'.tmp-ha-export-tree-ABC123';abandoned_tree.mkdir();(abandoned_tree/'payload').write_text('orphan')
        abandoned_archive=data/'.tmp-ha-export-ABC123';abandoned_archive.write_text('orphan')
        leftovers.extend([abandoned_tree,abandoned_archive])
        # Only our exact tempfile patterns may be removed; arbitrary dotfiles and
        # similarly named files must survive startup.
        keep=[data/'.tmp-ha-download-keep-me',data/'.tmp-other-ABC123']
        for p in keep:p.write_text('keep')
        restored=self.engine()
        self.assertEqual(self.contents(restored),expected)
        self.assertTrue(all(not p.exists() for p in leftovers))
        self.assertTrue(all(p.read_text()=='keep' for p in keep))

    def test_revision_flag_off_partial_updates_merge_request_state(self):
        engine = self.engine(enabled=False)
        response=api(engine.base,'/1/indexes/docs/batch','POST',{'requests':[
            {'action':'addObject','body':{'objectID':'new','x':'saved'}},
            {'action':'partialUpdateObject','body':{'objectID':'new','y':'partial'}}]})
        self.assertEqual(response['objectIDs'],['new','new'])
        hits=api(engine.base,'/1/indexes/docs/query','POST',{'query':'','hitsPerPage':10})['hits']
        self.assertEqual(len(hits),1)
        self.assertEqual({k:api(engine.base,'/1/indexes/docs/new')[k] for k in ('x','y')},
                         {'x':'saved','y':'partial'})
        rows=api(engine.base,'/internal/ops?tenant_id=docs&since_seq=0')['ops']
        bodies=[row['payload']['body'] for row in rows if row['op_type']=='upsert']
        self.assertEqual(bodies,[{'_id':'new','x':'saved','y':'partial'}])

    def test_revision_flag_off_partial_by_body_id_is_refused_before_any_write(self):
        # `id` is an ordinary attribute, never an identity: a partial update
        # naming its record only by `id` refuses the whole batch before any
        # write, so the staged add is not stored and no op row exists.
        engine=self.engine(enabled=False)
        status,raw,_=request(engine.base+'/1/indexes/docs/batch','POST',{'requests':[
            {'action':'addObject','body':{'objectID':'alias','x':'saved'}},
            {'action':'partialUpdateObject','body':{'id':'alias','y':'partial'}}]})
        self.assertEqual(status,400,raw)
        self.assertEqual(request(engine.base+'/1/indexes/docs/alias')[0],404)
        status,raw,_=request(engine.base+'/internal/ops?tenant_id=docs&since_seq=0')
        self.assertIn(status,(200,404),raw)
        rows=json.loads(raw)['ops'] if status==200 else []
        self.assertEqual(rows,[])

    def test_revision_put_timeout_admits_replacement_before_wait(self):
        proxy=self.proxy();engine=self.engine(proxy=proxy)
        status,raw,_=self.batch(engine,[{'objectID':'replace','marker':'old'}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
        proxy.mode='interrupt'
        status,_,_=request(engine.base+'/1/indexes/docs/replace','PUT',{'marker':'new'})
        self.assertEqual(status,503)
        proxy.mode='normal'
        # A subsequent confirmed sentinel establishes that the backlog passed.
        status,raw,_=self.batch(engine,[{'objectID':'sentinel','marker':'done'}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
        self.assertEqual(api(engine.base,'/1/indexes/docs/replace')['marker'],'new')
        self.restore_equals_primary(engine)

    def test_revision_mixed_timeout_admits_all_parts_before_wait(self):
        proxy=self.proxy();engine=self.engine(proxy=proxy)
        status,raw,_=self.batch(engine,[{'objectID':'remove','marker':'old'}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
        proxy.mode='interrupt'
        status,_,_=request(engine.base+'/1/indexes/docs/batch','POST',{'requests':[
            {'action':'deleteObject','body':{'objectID':'remove'}},
            {'action':'addObject','body':{'objectID':'added','marker':'new'}}]})
        self.assertEqual(status,503)
        proxy.mode='normal'
        status,raw,_=self.batch(engine,[{'objectID':'sentinel','marker':'done'}])
        self.assertEqual(status,200,raw)
        wait_for_published(engine.base,json.loads(raw)['taskID'],tenant='docs',timeout=15)
        self.assertEqual(request(engine.base+'/1/indexes/docs/remove')[0],404)
        self.assertEqual(api(engine.base,'/1/indexes/docs/added')['marker'],'new')
        self.restore_equals_primary(engine)
