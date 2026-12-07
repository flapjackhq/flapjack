"""Published HA language settings cover native postings as well as the file."""
import concurrent.futures,json,re,shutil,time
from pathlib import Path
from step1_probe import api,request
class LanguageCases:
    def language_documents(self):
        return [{'objectID':'english','title':'running','category':'west','nil':None},
                {'objectID':'cjk','title':'東京タワー観光','category':'east','nil':None}]

    def language_hits(self,engine,query):
        result=api(engine.base,'/1/indexes/docs/query','POST',{'query':query,'queryType':'prefixNone','typoTolerance':False})
        return result['nbHits']

    def assert_language_view(self,engine,stemmed):
        self.assertEqual(self.language_hits(engine,'run'),1 if stemmed else 0,'published language setting did not rebuild stored English tokens')
        self.assertEqual(self.language_hits(engine,'京'),0 if stemmed else 1,'published language setting did not rebuild stored CJK tokens')
        self.assert_acknowledged_documents(engine,{doc['objectID']:doc for doc in self.language_documents()})

    def prepare_language_index(self,writer):
        initial=self.metadata_call(writer,'PUT','settings',{'indexLanguages':[]})
        self.wait_settings_published(writer,initial['taskID'])
        code,raw,_=self.batch(writer,self.language_documents())
        self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        self.assert_language_view(writer,False)

    def test_ha_language_settings_rebuild_writer_follower_and_restore(self):
        writer=self.engine(extra_env={'FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1'})
        self.prepare_language_index(writer)
        follower=self.engine('follower',promote=False)
        self.assert_language_view(follower,False)
        change=self.metadata_call(writer,'PUT','settings',{'indexLanguages':['en']})
        self.wait_settings_published(writer,change['taskID'])
        # A persisted settings row plus intact stored records distinguish this
        # native-token bug from lost accepted data or a missing log operation.
        self.assert_acknowledged_documents(writer,{doc['objectID']:doc for doc in self.language_documents()})
        self.assertTrue(any(row['op_type']=='settings' and row['payload'].get('indexLanguages')==['en'] for row in self.committed_rows()))
        self.assert_language_view(writer,True)
        deadline=time.monotonic()+15
        while True:
            code,raw,_=request(follower.base+f'/1/indexes/docs/task/{change["taskID"]}')
            if code==200 and json.loads(raw)['status']=='published':break
            self.assertIn(code,(200,404),raw)
            self.assertLess(time.monotonic(),deadline,raw);time.sleep(.02)
        self.assert_language_view(follower,True)
        log_restored=self.engine('language-log-restore',promote=False);self.assert_language_view(log_restored,True)
        api(writer.base,'/1/indexes/docs/snapshot','POST',{})
        snapshot_restored=self.engine('language-snapshot-restore',promote=False);self.assert_language_view(snapshot_restored,True)
        self.assertEqual(self.promote(follower,2)[0],200)
        self.assertEqual(json.loads(request(follower.base+f'/1/indexes/docs/task/{change["taskID"]}')[1])['status'],'published')
        reset=self.metadata_call(follower,'PUT','settings',{'indexLanguages':[]});self.wait_settings_published(follower,reset['taskID']);self.assert_language_view(follower,False)
        mixed=self.metadata_call(follower,'PUT','settings',{'indexLanguages':['en'],'attributesForFaceting':['category']})
        self.wait_settings_published(follower,mixed['taskID']);self.assert_language_view(follower,True)
        facets=api(follower.base,'/1/indexes/docs/query','POST',{'query':'','facets':['category']})['facets']
        self.assertEqual(facets['category'],{'east':1,'west':1})
        final=self.engine('language-final-restore',promote=False);self.assert_language_view(final,True)
        self.measurements['language_settings']={'language_only_changes':2,'mixed_language_facet_changes':1,'query_forms':2,'stored_documents':2,'fresh_restores':3,'promotions':1}

    def test_ha_language_effect_stays_inside_synced_metadata_receipt(self):
        gate=self.root/'metadata-effect'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_METADATA_EFFECT_GATE':str(gate),'TOKIO_WORKER_THREADS':'4','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1'})
        self.prepare_language_index(writer)
        path=self.root/'data/docs';before=int((path/'committed_seq').read_text())
        gate.with_suffix('.armed').write_text('arm')
        change=self.metadata_call(writer,'PUT','settings',{'indexLanguages':['en'],'attributesForFaceting':['category']})
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            snapshot=None
            try:
                deadline=time.monotonic()+15
                while not gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(),deadline,'metadata effect gate not reached');time.sleep(.01)
                sequence=int(gate.with_suffix('.reached').read_text());self.assertGreater(sequence,before)
                self.assertEqual(int((path/'committed_seq').read_text()),before)
                settings=json.loads((path/'settings.json').read_text());self.assertEqual(settings.get('indexLanguages',[]),[])
                rows=[json.loads(line) for segment in sorted((path/'oplog').glob('segment_*.jsonl')) for line in segment.read_text().splitlines()]
                self.assertTrue(any(row['seq']==sequence and row['op_type']=='settings' and row['payload']['_flapjack_ha_task']['number']==change['taskID'] for row in rows),'effect ran before its synced row')
                self.assertFalse(any(row['payload'].get('_flapjack_ha_task',{}).get('number')==change['taskID'] for obj in self.logs() for row in obj['entries']),'unapplied settings row reached S3')
                snapshot=pool.submit(request,writer.base+'/1/indexes/docs/snapshot','POST',{})
                time.sleep(.2);self.assertFalse(snapshot.done(),'snapshot escaped the metadata effect receipt')
            finally:gate.with_suffix('.release').write_text('release')
            if snapshot is not None:
                code,raw,_=snapshot.result(timeout=20);self.assertEqual(code,200,raw);self.assertGreaterEqual(json.loads(raw)['contents_seq'],sequence)
        self.wait_settings_published(writer,change['taskID']);self.assert_language_view(writer,True)
        writer.process.kill();writer.process.wait();shutil.rmtree(self.root/'data')
        fresh=self.engine('language-effect-restore');self.assert_language_view(fresh,True)
        self.measurements['language_receipt']={'row_synced_before_effect':True,'published_before_effect':False,'snapshot_blocked_until_effect':True,'restored_documents':2}

    def check_metadata_crash_same_disk(self,language,file_ahead=False):
        gate=self.root/'metadata-crash'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_METADATA_EFFECT_GATE':str(gate),'TOKIO_WORKER_THREADS':'4','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1'})
        self.prepare_language_index(writer)
        before=int((self.root/'data/docs/committed_seq').read_text())
        gate.with_suffix('.armed').write_text('arm')
        requested={'indexLanguages':['en']} if language else {'attributesForFaceting':['category']}
        change=self.metadata_call(writer,'PUT','settings',requested)
        deadline=time.monotonic()+15
        while not gate.with_suffix('.reached').exists():
            self.assertLess(time.monotonic(),deadline,'metadata crash gate not reached');time.sleep(.01)
        seq=int(gate.with_suffix('.reached').read_text());self.assertGreater(seq,before)
        writer.process.kill();writer.process.wait()
        if file_ahead:
            file=self.root/'data/docs/settings.json'
            saved=json.loads(file.read_text());saved.update(requested);file.write_text(json.dumps(saved))
        restarted=self.engine(extra_env={'FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1'})
        self.assert_acknowledged_documents(restarted,{doc['objectID']:doc for doc in self.language_documents()})
        if language:self.assert_language_view(restarted,True)
        else:
            self.assertEqual(api(restarted.base,'/1/indexes/docs/query','POST',{'query':'','facets':['category']})['facets']['category'],{'east':1,'west':1})
        self.assertGreaterEqual(int((self.root/'data/docs/committed_seq').read_text()),seq)
        code,raw,_=self.batch(restarted,[{'objectID':'after-recovery','title':'walked','category':'north'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(restarted,json.loads(raw)['taskID'])
        self.assertIn('after-recovery',self.contents(restarted))
        self.measurements['same_disk_metadata_recovery']={'language':language,'synced_seq':seq,'accepted_following_write':True}

    def test_ha_language_synced_row_crash_reopens_same_disk(self):
        self.check_metadata_crash_same_disk(True)

    def test_ha_facet_synced_row_crash_reopens_same_disk(self):
        self.check_metadata_crash_same_disk(False)

    def test_ha_language_recovery_rebuilds_even_when_settings_file_matches(self):
        self.check_metadata_crash_same_disk(True,True)

    def test_ha_facet_recovery_rebuilds_even_when_settings_file_matches(self):
        self.check_metadata_crash_same_disk(False,True)

    def test_ha_local_task_floor_survives_two_restarts_before_upload(self):
        gate=self.root/'task-floor-effect';hold=self.root/'hold-uploader'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_METADATA_EFFECT_GATE':str(gate),'TOKIO_WORKER_THREADS':'4','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1'})
        self.prepare_language_index(writer)
        gate.with_suffix('.armed').write_text('arm')
        self.metadata_call(writer,'PUT','settings',{'indexLanguages':['en']})
        deadline=time.monotonic()+15
        while not gate.with_suffix('.reached').exists():
            self.assertLess(time.monotonic(),deadline,'future-number row gate not reached');time.sleep(.01)
        seq=int(gate.with_suffix('.reached').read_text())
        writer.process.kill();writer.process.wait()
        # Exercise a future allocator floor, as when a confirmed task number
        # exceeds this process's wall-clock startup seed.
        future=int(time.time()*1000)+600000
        path=self.root/'data/docs'
        found=0
        for segment in sorted((path/'oplog').glob('segment_*.jsonl')):
            original=segment.read_bytes();lines=original.splitlines(keepends=True)
            for position,line in enumerate(lines):
                row=json.loads(line)
                if row['seq']==seq:
                    old=row['payload']['_flapjack_ha_task']['number']
                    updated,count=re.subn(rb'("number"\s*:\s*)'+str(old).encode()+rb'(?=[,}])',lambda match:match.group(1)+str(future).encode(),line)
                    self.assertEqual(count,1);self.assertEqual(len(updated),len(line),'keep durable append byte boundaries exact')
                    lines[position]=updated;found+=1
            updated=b''.join(lines);self.assertEqual(len(updated),len(original))
            if updated!=original:segment.write_bytes(updated)
        self.assertEqual(found,1)
        journal_path=path/'ha-log-state.json';journal=json.loads(journal_path.read_text())
        journal['max_task_number']=future-1;journal_path.write_text(json.dumps(journal))
        hold.write_text('hold before journal or upload')
        issued = {future}
        for restart in (1,2):
            engine=self.engine(extra_env={'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE':str(hold)})
            self.assert_language_view(engine,True)
            self.assertGreaterEqual(int((path/'committed_seq').read_text()),seq)
            current=json.loads(journal_path.read_text())
            self.assertEqual(current['max_task_number'],future-1)
            self.assertIsNone(current.get('pending'),'uploader must be held before journal creation')
            before = max(row['seq'] for row in self.committed_rows())
            code,raw,_=request(engine.base+'/1/indexes/docs/batch','POST',{'requests':[]})
            # The uploader is deliberately held below this no-op's acceptance
            # position. It must time out, not acknowledge that unconfirmed view.
            self.assertEqual(code,503,raw)
            # Recovered no-effect tasks now remain visible too. Identify this
            # admission by its new canonical row, never by counting old reads.
            added = [row for row in self.committed_rows() if row['seq'] > before]
            self.assertEqual(len(added), 1, f'restart {restart} did not append exactly one no-effect certificate')
            self.assertEqual(added[0]['op_type'], 'task_complete')
            frame = added[0]['payload']['_flapjack_ha_task']
            self.assertEqual((frame['ordinal'], frame['total'], frame['eligible']), (0, 1, True))
            allocated = frame['number']
            self.assertGreater(allocated, max(issued), f'restart {restart} reused a recovered task number')
            issued.add(allocated)
            status, reply, _ = request(engine.base+f'/1/indexes/docs/task/{allocated}')
            self.assertEqual(status, 200, reply)
            self.assertEqual(json.loads(reply)['status'], 'notPublished')
            code, raw, _ = request(engine.base+f'/1/indexes/docs/task/{future}')
            self.assertEqual(code, 200, raw)
            recovered = json.loads(raw)
            self.assertEqual(recovered['status'], 'notPublished')
            self.assertTrue(recovered['pendingTask'])
            self.assertEqual(recovered['sourceSeq'], seq, 'recovered frame lost its source position')
            engine.process.kill();engine.process.wait()
        self.assertFalse(any(row['payload'].get('_flapjack_ha_task',{}).get('number')==future for obj in self.logs() for row in obj['entries']))
        self.measurements['local_task_floor']={'restarts_before_upload':2,'future_frame':future,'reused_numbers':0}
