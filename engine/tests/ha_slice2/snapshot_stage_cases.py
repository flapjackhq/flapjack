"""HA staging releases write refusal before compression, retaining an exact tree."""
import concurrent.futures,io,json,tarfile,time,threading
from pathlib import Path
from step1_probe import api,request
class SnapshotStageCases:
    def test_snapshot_writer_stages_ahead_without_waiting_for_uploads(self):
        gate = self.root / 'snapshot-stage'
        hold = self.root / 'hold-uploader'
        writer = self.engine(extra_env={
            'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE': str(hold),
            'FLAPJACK_HA_TEST_SNAPSHOT_STAGE_GATE': str(gate),
            'FLAPJACK_HA_ACK_TIMEOUT_MS': '30000',
            'FLAPJACK_HA_SNAPSHOT_TIMEOUT_MS': '15000',
            'FLAPJACK_SNAPSHOT_INTERVAL': '86400', 'TOKIO_WORKER_THREADS': '4'})
        code, raw, _ = self.batch(writer, [{'objectID': 'before', 'marker': 'captured'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        hold.write_text('hold only the uploader')
        requests = []
        snapshot = None
        with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
            try:
                for batch in range(3):
                    requests.append(pool.submit(self.batch, writer,
                        [{'objectID': f'pending-{batch}-{i}', 'padding': 'x' * 99000}
                         for i in range(32)]))
                self.wait_for_committed_sequence(97)
                snapshot = pool.submit(request, writer.base + '/1/indexes/docs/snapshot', 'POST', {})
                self.wait_snapshot_stage_gate(gate, writer, timeout=2)
                # Capture has released the permit while the archive is still held.
                requests.append(pool.submit(self.batch, writer, [{'objectID': 'after-stage', 'marker': 'tail'}]))
                self.wait_for_committed_sequence(98)
                code, raw, _ = request(writer.base + '/1/indexes/docs/snapshot', 'POST', {}, timeout=2)
                self.assertEqual(code, 409, raw)
                self.assertEqual(self.status(writer)['snapshot_give_ups'], 0)
                self.assertFalse(snapshot.done())
            finally:
                hold.unlink(missing_ok=True)
                gate.with_suffix('.release').write_text('release')
                for future in requests:
                    code, raw, _ = future.result(timeout=30)
                    self.assertEqual(code, 200, raw)
                    self.wait_settings_published(writer, json.loads(raw)['taskID'])
                if snapshot is not None:
                    code, raw, _ = snapshot.result(timeout=30)
                    self.assertEqual(code, 200, raw)
                    captured = json.loads(raw)
        self.assertEqual(captured['source_seq'], 1)
        self.assertEqual(captured['contents_seq'], 97)
        objects = self.logs()
        containing = next(obj for obj in objects if any(row['seq'] == 97 for row in obj['entries']))
        self.assertGreater(containing['entries'][-1]['seq'], 97)
        fresh = self.engine('capture-restored', promote=False)
        expected = {'before': {'marker': 'captured'}, 'after-stage': {'marker': 'tail'}}
        expected.update((f'pending-{batch}-{i}', {'padding': 'x' * 99000})
                        for batch in range(3) for i in range(32))
        self.assert_acknowledged_documents(fresh, expected)
        self.measurements['writer_capture_ahead'] = {'cursor': 1, 'contents': 97,
            'restored_records': 98, 'same_index_collision_status': 409}

    def test_snapshot_empty_writer_without_a_write_queue_restores(self):
        writer = self.engine(extra_env={'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        code, raw, _ = request(writer.base + '/1/indexes/docs/snapshot', 'POST', {})
        self.assertEqual(code, 200, raw)
        captured = json.loads(raw)
        self.assertEqual(captured['source_seq'], 0)
        self.assertEqual(captured['contents_seq'], 0)
        fresh = self.engine('empty-capture-restored', promote=False)
        self.assertEqual(self.contents(fresh), {})

    def test_snapshot_ha_exports_refuse_without_quiescing_any_index(self):
        writer = self.engine()
        code, raw, _ = self.batch(writer, [{'objectID': 'retained', 'marker': 'kept'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        for path in ['/1/indexes/docs/export', '/1/indexes/second/export',
                     '/internal/snapshot/docs', '/internal/snapshot/second']:
            code, raw, _ = request(writer.base + path)
            self.assertEqual(code, 409, path)
            self.assertEqual(json.loads(raw)['message'], 'This operation is not available on a high-availability index')
        self.assert_acknowledged_documents(writer, {'retained': {'marker': 'kept'}})

    def test_snapshot_fenced_unconfirmed_contents_gives_up_without_archive_and_is_deletable(self):
        gate = self.root / 'fenced-stage'
        hold = self.root / 'held-uploader'
        writer = self.engine(extra_env={'TOKIO_WORKER_THREADS': '4',
            'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE': str(hold),
            'FLAPJACK_HA_TEST_SNAPSHOT_STAGE_GATE': str(gate),
            'FLAPJACK_HA_ACK_TIMEOUT_MS': '10000', 'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        code, raw, _ = self.batch(writer, [{'objectID': 'acknowledged', 'marker': 'kept'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        follower = self.engine('fenced-capture-follower', promote=False)
        self.wait_document(follower, 'acknowledged', {'marker': 'kept'})
        hold.write_text('unconfirmed rows stay local')
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            write = pool.submit(self.batch, writer, [{'objectID': 'unconfirmed', 'marker': 'not-acknowledged'}])
            snapshot = None
            try:
                self.wait_for_committed_sequence(2)
                snapshot = pool.submit(request, writer.base + '/1/indexes/docs/snapshot', 'POST', {})
                self.wait_snapshot_stage_gate(gate, writer)
                self.assertEqual(self.promote(follower, 2)[0], 200)
            finally:
                gate.with_suffix('.release').write_text('release')
                hold.unlink(missing_ok=True)
            code, raw, _ = write.result(timeout=15)
            if code == 200:
                self.stop_for_safety('200 from a stale writer', {'phase': 'unconfirmed capture after takeover'})
            self.assertEqual(code, 503, raw)
            if snapshot is not None:
                code, raw, headers = snapshot.result(timeout=15)
                self.assertEqual(code, 503, raw)
                self.assertEqual({key.lower(): value for key, value in headers.items()}.get('retry-after'), '1')
        self.assertFalse(self.snapshot_keys(), 'a fenced capture published an archive or note')
        self.assertFalse(list((self.root / 'data').glob('.tmp-ha-export*')))
        self.assertEqual(self.status(writer)['snapshot_give_ups'], 1)
        self.assert_acknowledged_documents(follower, {'acknowledged': {'marker': 'kept'}})
        self.retire_until_done(writer)
        self.assertFalse((self.root / 'data/docs').exists())

    def test_snapshot_retirement_during_publish_wait_completes_within_three_seconds(self):
        stage = self.root / 'retire-publish-stage'
        archive = self.root / 'retire-publish-archive'
        hold = self.root / 'retire-publish-uploader'
        writer = self.engine(extra_env={'TOKIO_WORKER_THREADS': '4',
            'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE': str(hold),
            'FLAPJACK_HA_TEST_SNAPSHOT_STAGE_GATE': str(stage),
            'FLAPJACK_HA_TEST_SNAPSHOT_ARCHIVE_GATE': str(archive),
            'FLAPJACK_HA_ACK_TIMEOUT_MS': '10000', 'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'marker': 'kept'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        hold.write_text('leave captured contents ahead of remote confirmation')
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            write = pool.submit(self.batch, writer, [{'objectID': 'pending'}])
            snapshot = None
            try:
                self.wait_for_committed_sequence(2)
                snapshot = pool.submit(request, writer.base + '/1/indexes/docs/snapshot', 'POST', {})
                self.wait_snapshot_stage_gate(stage, writer)
                stage.with_suffix('.release').write_text('release')
                # Only the confirmation wait separates the released stage from archive.
                time.sleep(.1)
                self.assertFalse(snapshot.done())
                self.assertFalse(archive.with_suffix('.reached').exists())
                self.assertEqual(self.status(writer)['source_seq'], 1)
                started = time.monotonic()
                self.retire_until_done(writer)
                elapsed = time.monotonic() - started
                self.assertLess(elapsed, 3, 'retirement waited for unconfirmed capture')
                code, raw, headers = snapshot.result(timeout=3)
                self.assertEqual(code, 503, raw)
                self.assertEqual({key.lower(): value for key, value in headers.items()}.get('retry-after'), '1')
                self.assertFalse(self.snapshot_keys())
                self.assertFalse((self.root / 'data/docs').exists())
                self.measurements['retire_publish_wait_ms'] = elapsed * 1000
            finally:
                hold.unlink(missing_ok=True)
                stage.with_suffix('.release').write_text('release')
                archive.with_suffix('.release').write_text('release')
                write.result(timeout=15)
                if snapshot is not None:
                    snapshot.result(timeout=15)

    def test_snapshot_retirement_during_compression_waits_then_completes(self):
        archive = self.root / 'retire-compression'
        writer = self.engine(extra_env={'TOKIO_WORKER_THREADS': '4',
            'FLAPJACK_HA_TEST_SNAPSHOT_ARCHIVE_GATE': str(archive),
            'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'marker': 'kept'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            snapshot = pool.submit(request, writer.base + '/1/indexes/docs/snapshot', 'POST', {})
            try:
                self.wait_snapshot_stage_gate(archive, writer)
                started = time.monotonic()
                retirement = pool.submit(self.retire_until_done, writer)
                # Existing whole-attempt lifetime owns compression until it ends.
                time.sleep(.1)
                self.assertFalse(retirement.done())
                self.assertTrue((self.root / 'data/docs').exists())
            finally:
                archive.with_suffix('.release').write_text('release')
            retirement.result(timeout=15)
            code, raw, _ = snapshot.result(timeout=15)
            self.assertNotEqual(code, 200, raw)
            self.assertFalse(self.snapshot_keys(), 'retired compression uploaded an archive or note')
            self.assertFalse((self.root / 'data/docs').exists())
            self.measurements['retire_compression_ms'] = (time.monotonic() - started) * 1000

    def test_snapshot_exports_remain_available_without_ha(self):
        ordinary = self.engine(enabled=False)
        code, raw, _ = self.batch(ordinary, [{'objectID': 'ordinary', 'marker': 'kept'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(ordinary, json.loads(raw)['taskID'])
        for path in ['/1/indexes/docs/export', '/internal/snapshot/docs']:
            code, raw, _ = request(ordinary.base + path)
            self.assertEqual(code, 200, path)
            self.assertTrue(raw.startswith(b'\x1f\x8b'))
        self.assert_acknowledged_documents(ordinary, {'ordinary': {'marker': 'kept'}})

    def test_follower_snapshot_captures_complete_during_continuous_replay(self):
        writer = self.engine(extra_env={'TOKIO_WORKER_THREADS': '4', 'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        follower = self.engine('continuous-follower', promote=False,
                               extra_env={'TOKIO_WORKER_THREADS': '4', 'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        stop = threading.Event()
        expected = {}
        completed = []
        def write():
            for turn in range(300):
                docs = [{'objectID': f'stable-{i}', 'value': turn} for i in range(8)]
                code, raw, _ = self.batch(writer, docs)
                self.assertEqual(code, 200, raw)
                self.wait_settings_published(writer, json.loads(raw)['taskID'])
                expected.update((doc['objectID'], doc) for doc in docs)
                completed.append(json.loads(raw)['taskID'])
                if stop.wait(.01):
                    return
            self.fail('writer exhausted bounded work before five follower captures')
        captures = []
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            writing = pool.submit(write)
            try:
                previous = 0
                for _ in range(5):
                    deadline = time.monotonic() + 20
                    while self.status(follower)['source_seq'] <= previous:
                        if writing.done():
                            writing.result()
                        self.assertLess(time.monotonic(), deadline, 'continuous replay did not advance')
                        time.sleep(.02)
                    capture = api(follower.base, '/1/indexes/docs/snapshot', 'POST', {})
                    self.assertEqual(capture['source_seq'], capture['contents_seq'])
                    previous = capture['contents_seq']
                    captures.append(capture)
                    self.assertFalse(writing.done(), 'captures only ran after replay became idle')
            finally:
                stop.set()
                writing.result(timeout=30)
        self.assertGreater(len(completed), 1)
        end = self.status(writer)['source_seq']
        deadline = time.monotonic() + 20
        while self.status(follower)['source_seq'] < end:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(.02)
        self.assertEqual(set(self.assert_acknowledged_documents(writer, expected)), set(expected))
        self.assertEqual(set(self.assert_acknowledged_documents(follower, expected)), set(expected))
        self.measurements['continuous_follower_capture'] = {'captures': len(captures),
            'completed_tasks': len(completed), 'last_source_seq': end, 'missing_records': 0}

    def test_writer_settings_clear_and_replacement_succeed_while_archive_is_held(self):
        if self.store.real_s3:
            self.skipTest('archive reselection is a disposable local-store control')
        gate = self.root / 'metadata-archive'
        writer = self.engine(extra_env={'TOKIO_WORKER_THREADS': '4',
            'FLAPJACK_HA_TEST_SNAPSHOT_ARCHIVE_GATE': str(gate), 'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'brand': 'old'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            snapshot = pool.submit(request, writer.base + '/1/indexes/docs/snapshot', 'POST', {})
            try:
                self.wait_snapshot_stage_gate(gate, writer)
                code, raw, _ = self.batch(writer, [{'objectID': 'during', 'brand': 'new'}])
                self.assertEqual(code, 200, raw)
                self.wait_settings_published(writer, json.loads(raw)['taskID'])
                changed = self.metadata_call(writer, 'PUT', 'settings', {'attributesForFaceting': ['brand']})
                self.wait_settings_published(writer, changed['taskID'])
                cleared = self.metadata_call(writer, 'POST', 'clear', {})
                self.wait_settings_published(writer, cleared['taskID'])
                self.assertEqual(self.contents(writer), {})
                # A normal opaque replacement ID may be 32 hexadecimal characters.
                identity = '0123456789abcdef0123456789abcdef'
                code, raw, _ = self.replace_stage_call(writer, identity, 0, [{'objectID': 'replacement', 'brand': 'final'}])
                self.assertEqual(code, 200, raw)
                self.wait_settings_published(writer, json.loads(raw)['taskID'])
                self.assertFalse(snapshot.done(), 'operations only ran after the capture completed')
            finally:
                gate.with_suffix('.release').write_text('release')
                code, raw, _ = snapshot.result(timeout=30)
                self.assertEqual(code, 200, raw)
        captures = [json.loads(raw)]
        specimens = []
        def preserve(capture):
            code, archive, _ = self.remote(capture['key'])
            self.assertEqual(code, 200)
            code, note, _ = self.remote(capture['key'] + '.json')
            self.assertEqual(code, 200)
            specimens.append((capture['key'], archive, note))
        preserve(captures[-1])
        captures.append(api(writer.base, '/1/indexes/docs/snapshot', 'POST', {}))
        preserve(captures[-1])
        code, wire, _ = self.remote(captures[-1]['key'])
        self.assertEqual(code, 200)
        with tarfile.open(fileobj=io.BytesIO(wire), mode='r:gz') as archive:
            files = {str(Path(info.name)) for info in archive if info.isfile()}
        self.assertIn('replace/' + identity + '/0', files)
        code, raw, _ = self.replace_commit_call(writer, identity, 1)
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        captures.append(api(writer.base, '/1/indexes/docs/snapshot', 'POST', {}))
        preserve(captures[-1])
        self.assertEqual(len(captures), 3)
        expected = {'replacement': {'objectID': 'replacement', 'brand': 'final'}}
        self.assertEqual(self.contents(writer), expected)
        for number, (key, archive, note) in enumerate(specimens):
            # Re-select each captured archive, including one removed by normal
            # keep-two retention. The unchanged remote log supplies its tail.
            for other in self.snapshot_keys():
                if other.endswith('.json'):
                    self.assertIn(self.store.request('/' + self.bucket + '/' + other, 'DELETE')[0], (200, 204))
            self.assertIn(self.remote(key, 'PUT', archive, {'If-None-Match': '*'})[0], (200, 412))
            self.assertEqual(self.remote(key + '.json', 'PUT', note, {'If-None-Match': '*'})[0], 200)
            fresh = self.engine('metadata-capture-restored-' + str(number), promote=False)
            self.assertEqual(set(self.assert_acknowledged_documents(fresh, expected)), set(expected))
        self.measurements['writer_capture_metadata'] = {'captures': 3, 'settings': 1,
            'clear': 1, 'replacement_parts_captured': 1, 'replacement_commits': 1}

    def test_vector_batch_after_capture_does_not_change_staged_vector_files(self):
        gate = self.root / 'vector-stage'
        gate.with_suffix('.release').write_text('setup snapshots may pass')
        writer, _, _ = self.vector_setup(extra_env={
            'TOKIO_WORKER_THREADS': '4', 'FLAPJACK_HA_TEST_SNAPSHOT_STAGE_GATE': str(gate),
            'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        gate.with_suffix('.release').unlink()
        gate.with_suffix('.reached').unlink()
        vectors = self.root / 'data/docs/vectors'
        original = {path.name: path.read_bytes() for path in vectors.iterdir() if path.is_file()}
        self.assertIn('index.usearch', original)
        self.assertIn('id_map.json', original)
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            snapshot = pool.submit(request, writer.base + '/1/indexes/docs/snapshot', 'POST', {})
            try:
                self.wait_snapshot_stage_gate(gate, writer)
                self.assertEqual(self.vector_batch(writer, [{'objectID': 'old', 'title': 'changed',
                    '_vectors': {'default': [1.0, 0.0, 0.0]}}])[0], 200)
                self.assertNotEqual((vectors / 'index.usearch').read_bytes(), original['index.usearch'])
            finally:
                gate.with_suffix('.release').write_text('release')
                code, raw, _ = snapshot.result(timeout=30)
                self.assertEqual(code, 200, raw)
        code, wire, _ = self.remote(json.loads(raw)['key'])
        self.assertEqual(code, 200)
        with tarfile.open(fileobj=io.BytesIO(wire), mode='r:gz') as archive:
            staged = {str(Path(info.name)).split('/', 1)[1]: archive.extractfile(info).read()
                      for info in archive if info.isfile() and str(Path(info.name)).startswith('vectors/')}
        self.assertEqual(staged, original)
        fresh = self.vector_engine('vector-capture-restored', promote=False)
        expected = self.contents(writer)
        self.assertEqual(set(self.assert_acknowledged_documents(fresh, expected)), set(expected))
        self.assertEqual(self.vector_query(fresh)['hits'], self.vector_query(writer)['hits'])

    def test_snapshot_capture_reports_bounded_hold_without_merge_or_oplog_copy(self):
        writer=self.engine(extra_env={
            'RUST_LOG':'warn,flapjack_snapshot_timing=debug,flapjack::index::ha_log::snapshot_capture=info',
            'FLAPJACK_LOG_FORMAT':'json'})
        code,raw,_=self.batch(writer,[{'objectID':'measured','marker':'snapshot','payload':'x'*4096}])
        self.assertEqual(code,200,raw);self.wait_settings_published(writer,json.loads(raw)['taskID'])
        code,raw,_=request(writer.base+'/1/indexes/docs/snapshot','POST',{})
        self.assertEqual(code,200,raw)
        response=json.loads(raw)
        events=[]
        for line in Path(writer.log.name).read_text().splitlines():
            if not line.startswith('{'):continue
            event=json.loads(line)
            fields=event['fields']
            fields['_timing_id']=event.get('span',{}).get('timing_id')
            events.append(fields)
        attempts=[event for event in events if event.get('message')=='HA snapshot attempt']
        self.assertEqual(len(attempts),1,events)
        attempt=attempts[0]
        self.assertEqual(attempt['outcome'],'done')
        self.assertGreaterEqual(attempt['wait_ms'],0)
        self.assertGreater(attempt['hold_ms'],0)
        self.assertLessEqual(attempt['hold_ms'],2000)
        self.assertGreater(attempt['bytes_copied'],0)
        self.assertGreater(attempt['files_linked'],0)
        self.assertIsNotNone(attempt['_timing_id'])
        self.assertFalse([event for event in events if event.get('reason')=='channel_closed'],events)
        self.assertEqual(response['write_quiesce_ms'],attempt['hold_ms'])
        self.assertGreaterEqual(response['contents_seq'],response['source_seq'])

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
