"""HA staging releases write refusal before compression, retaining an exact tree."""
import concurrent.futures,json,time
from pathlib import Path
from step1_probe import api,request
class SnapshotStageCases:
    def wait_snapshot_stage_gate(self,path,engine,timeout=15):
        deadline=time.monotonic()+timeout
        while not path.with_suffix('.reached').exists():
            self.assertIsNone(engine.process.poll(),'engine exited before snapshot gate')
            self.assertLess(time.monotonic(),deadline,'snapshot gate not reached: '+str(path))
            time.sleep(.01)

    def test_snapshot_staged_tree_allows_confirmed_write_during_archive(self):
        gate=self.root/'snapshot-stage'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_SNAPSHOT_STAGE_GATE':str(gate)})
        self.assertEqual(self.batch(writer,[{'objectID':'before','marker':'captured'}])[0],200)
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            snapshot=pool.submit(request,writer.base+'/1/indexes/docs/snapshot','POST',{})
            try:
                self.wait_snapshot_stage_gate(gate,writer)
                self.assertTrue(list((self.root/'data').glob('.tmp-ha-export-tree-*')))
                code,raw,_=self.batch(writer,[{'objectID':'during','marker':'after-stage'}])
                self.assertEqual(code,200,raw)
                self.assertFalse(snapshot.done(),'archive gate must still be held')
            finally:gate.with_suffix('.release').write_text('release')
            code,raw,_=snapshot.result(timeout=20);self.assertEqual(code,200,raw)
        note=json.loads(raw);self.assertEqual(note['source_seq'],1)
        expected={'before':{'marker':'captured'},'during':{'marker':'after-stage'}}
        self.restore_matches_acks(writer,expected)
        self.measurements['stage_write']={'writes_confirmed_while_archive_held':1,'snapshot_source_seq':1,'restored_documents':2}

    def snapshot_stage_kill_case(self,point):
        gate=self.root/('snapshot-'+point.lower())
        proxy=self.proxy();writer=self.engine(proxy=proxy,extra_env={f'FLAPJACK_HA_TEST_SNAPSHOT_{point}_GATE':str(gate)})
        self.assertEqual(self.batch(writer,[{'objectID':'accepted','marker':point}])[0],200)
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            snapshot=pool.submit(request,writer.base+'/1/indexes/docs/snapshot','POST',{})
            try:
                self.wait_snapshot_stage_gate(gate,writer)
                self.assertTrue(list((self.root/'data').glob('.tmp-ha-*')))
                self.assertFalse(any(key.endswith('.tar.gz.json') for key in self.registration_object_keys()))
                writer.process.kill();writer.process.wait()
            finally:gate.with_suffix('.release').write_text('release')
            try:
                code,raw,_=snapshot.result(timeout=5)
                self.assertNotEqual(code,200,raw)
            except OSError:pass
        resumed=self.engine(proxy=proxy,promote=False)
        self.assertFalse(list((self.root/'data').glob('.tmp-ha-*')),'startup leaked staged or verify files')
        self.assertFalse(any(key.endswith('.tar.gz.json') for key in self.registration_object_keys()))
        self.assert_acknowledged_documents(resumed,{'accepted':{'marker':point}})
        self.measurements['stage_kill_'+point.lower()]={'notes':0,'temporary_files_after_restart':0,'accepted_documents':1}

    def test_snapshot_kill_after_stage_has_no_note_or_temporary_files(self):
        self.snapshot_stage_kill_case('STAGE')

    def test_snapshot_kill_after_archive_has_no_note_or_temporary_files(self):
        self.snapshot_stage_kill_case('ARCHIVE')

    def test_snapshot_kill_after_archive_upload_has_no_note_or_temporary_files(self):
        self.snapshot_stage_kill_case('UPLOAD')

    def test_snapshot_startup_cleans_exact_verify_orphans(self):
        root=self.root/'data';root.mkdir()
        owned=root/'.tmp-ha-verify-Ab12cd';owned.write_bytes(b'interrupted verification')
        foreign=root/'.tmp-ha-verify-Ab12cd-extra';foreign.write_bytes(b'not owned by tempfile')
        writer=self.engine()
        self.assertFalse(owned.exists(),'startup did not clean exact owned verification file')
        self.assertTrue(foreign.exists(),'startup removed an unowned similarly named file')
        self.assertEqual(self.batch(writer,[{'objectID':'still-healthy'}])[0],200)

    def test_snapshot_staged_before_promotion_restores_new_writer(self):
        gate=self.root/'snapshot-stage'
        writer=self.engine(extra_env={'FLAPJACK_HA_TEST_SNAPSHOT_STAGE_GATE':str(gate)})
        follower=self.engine('follower',promote=False)
        self.assertEqual(self.batch(writer,[{'objectID':'before','marker':'captured'}])[0],200)
        self.wait_document(follower,'before',{'marker':'captured'})
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            snapshot=pool.submit(request,writer.base+'/1/indexes/docs/snapshot','POST',{})
            try:
                self.wait_snapshot_stage_gate(gate,writer)
                self.assertEqual(self.promote(follower,2)[0],200)
                self.assertEqual(self.batch(follower,[{'objectID':'after','marker':'new-writer'}])[0],200)
            finally:gate.with_suffix('.release').write_text('release')
            code,raw,_=snapshot.result(timeout=20);self.assertEqual(code,200,raw)
        self.assertEqual(json.loads(raw)['source_seq'],1)
        writer.process.kill();writer.process.wait()
        self.restore_matches_acks(follower,{'before':{'marker':'captured'},'after':{'marker':'new-writer'}})
        self.measurements['stage_promotion']={'promotions_during_archive':1,'restored_documents':2}
