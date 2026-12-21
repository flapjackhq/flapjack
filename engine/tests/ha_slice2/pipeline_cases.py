"""Opt-in HA numbering, log confirmation, application and task publication."""
import json
import shutil
from step1_probe import api, request


class PipelineCases:
    def test_pipeline8_confirmed_write_precedes_apply_and_survives_disk_loss(self):
        import time
        gate = self.root/'apply-held'
        writer = self.engine(extra_env={
            'FLAPJACK_HA_PIPELINE': '1', 'FLAPJACK_HA_ACK_TIMEOUT_MS': '1500',
            'FLAPJACK_HA_TEST_APPLY_GATE': str(gate)})
        seed = {'objectID': 'seed', 'marker': 'snapshot'}
        code, raw, _ = self.batch(writer, [seed])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        expected = {seed['objectID']: seed}
        tasks = []
        try:
            gate.with_suffix('.armed').write_text('hold APPLY')
            for turn in range(2):
                document = {'objectID': f'confirmed-{turn}', 'marker': 'before-apply'}
                code, raw, _ = self.batch(writer, [document])
                self.assertEqual(code, 200, 'S3-confirmed write waited for held APPLY: '+raw.decode())
                task = json.loads(raw)['taskID']; tasks.append(task)
                expected[document['objectID']] = document
                deadline = time.monotonic()+5
                while not gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(), deadline, 'APPLY did not reach its real row gate')
                    time.sleep(.01)
                sequence = int(gate.with_suffix('.reached').read_text())
                committed = int((self.root/'data/docs/committed_seq').read_text())
                self.assertLess(committed, sequence, 'fault must hold before searchable publication')
                rows = [row for obj in self.logs() for row in obj['entries']
                        if row['payload'].get('objectID') == document['objectID']]
                self.assertEqual(len(rows), 1, '200 needs exactly one durable row for this upsert')
                self.assertEqual(rows[0]['payload']['_flapjack_ha_task']['number'], task)
                code, raw, _ = request(writer.base+f'/1/indexes/docs/task/{task}')
                self.assertEqual(code, 200, raw)
                self.assertEqual(json.loads(raw)['status'], 'notPublished')
                self.assertFalse(gate.with_suffix('.release').exists())
                if turn == 0:
                    gate.with_suffix('.release').write_text('apply')
                    self.wait_settings_published(writer, task)
                    self.assertEqual(api(writer.base, '/1/indexes/docs/'+document['objectID']), document)
                    gate.with_suffix('.release').unlink()
                    gate.with_suffix('.reached').unlink()
            # Both200s are recorded before killing the paused writer and losing its folder.
            writer.process.kill(); writer.process.wait()
            shutil.rmtree(self.root/'data')
        finally:
            gate.with_suffix('.release').write_text('cleanup')
        restored = self.engine('fresh-after-confirmation', extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        for task in tasks:
            self.wait_settings_published(restored, task)
        self.assert_acknowledged_documents(restored, expected)
        self.measurements['pipeline8_confirmation'] = {
            'confirmed_before_apply': len(tasks), 'restored_acknowledged_records': len(expected),
            'snapshot_plus_log': True, 'missing_acknowledged_records': 0}

    def test_pipeline8_no_effect_marker_confirms_before_apply_but_is_not_published(self):
        gate = self.root/'marker-apply-held'
        writer = self.engine(extra_env={
            'FLAPJACK_HA_PIPELINE': '1', 'FLAPJACK_HA_ACK_TIMEOUT_MS': '1500',
            'FLAPJACK_HA_TEST_APPLY_GATE': str(gate)})
        seed = {'objectID': 'marker-seed', 'marker': 'unchanged'}
        code, raw, _ = self.batch(writer, [seed]); self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        gate.with_suffix('.armed').write_text('hold marker APPLY')
        try:
            code, raw, _ = self.batch(writer, [])
            self.assertEqual(code, 200, 'confirmed no-effect marker waited for APPLY: '+raw.decode())
            task = json.loads(raw)['taskID']
            code, raw, _ = request(writer.base+f'/1/indexes/docs/task/{task}')
            self.assertEqual(code, 200, raw)
            self.assertEqual(json.loads(raw)['status'], 'notPublished')
            rows = [row for obj in self.logs() for row in obj['entries']
                    if row['payload'].get('_flapjack_ha_task', {}).get('number') == task]
            self.assertEqual([row['op_type'] for row in rows], ['task_complete'])
        finally:
            gate.with_suffix('.release').write_text('cleanup')
        self.wait_settings_published(writer, task)
        self.assert_acknowledged_documents(writer, {seed['objectID']: seed})

    def test_pipeline5_all_add_batch_late_vector_validation_admits_nothing(self):
        import subprocess
        build = json.loads(subprocess.check_output([str(self.binary), 'build-info', '--json']))
        self.assertIn('vector-search', build['features'], 'this gate requires the vector-enabled engine')
        initial = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        initial.process.kill()
        initial.process.wait()
        settings = self.root/'data/docs/settings.json'
        configured = json.loads(settings.read_text()) if settings.exists() else {}
        configured['embedders'] = {'default': {'source': 'userProvided', 'dimensions': 3}}
        settings.write_text(json.dumps(configured))
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        before_local, before_remote = self.committed_rows(), self.logs()
        records = [
            {'objectID': 'valid-before-invalid', 'title': 'valid prefix',
             '_vectors': {'default': [1., 0., 0.]}},
            {'objectID': 'invalid-dimensions', 'title': 'invalid suffix',
             '_vectors': {'default': [1., 0.]}},
        ]
        code, raw, _ = self.batch(writer, records)
        local, remote = self.committed_rows(), self.logs()
        present = self.contents(writer)
        self.measurements['pipeline_late_vector_validation'] = {
            'status': code, 'records_written': len(present),
            'new_local_rows': len(local)-len(before_local),
            'new_remote_objects': len(remote)-len(before_remote),
        }
        self.assertEqual(code, 400, raw)
        self.assertIn('dimensions', json.loads(raw)['message'])
        self.assertNotIn('taskID', json.loads(raw))
        self.assertEqual(present, {}, 'the valid prefix was admitted before the invalid suffix')
        self.assertEqual(local, before_local, 'late validation numbered a local row')
        self.assertEqual(remote, before_remote, 'late validation uploaded a log row')

    def test_pipeline6_same_disk_restart_reconstructs_numbered_task_before_publication(self):
        seed = {'objectID': 'published-seed', 'marker': 'accepted'}
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        code, raw, _ = self.batch(writer, [seed])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        writer.process.kill(); writer.process.wait()
        upload_hold = self.root/'hold-fault-upload'
        upload_hold.touch()
        writer = self.engine(extra_env={
            'FLAPJACK_HA_PIPELINE': '1',
            'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE': str(upload_hold), 'FLAPJACK_HA_ACK_TIMEOUT_MS': '2000',
            'FLAPJACK_HA_TEST_PANIC_APPLY': '1'})
        pending = {'objectID': 'numbered-tail', 'marker': 'unacknowledged'}
        code, raw, _ = self.batch(writer, [pending])
        self.assertEqual(code, 503, raw)
        self.assertEqual(self.status(writer)['state'], 'needs_rebuild')
        rows = []
        for segment in (self.root/'data/docs/oplog').glob('segment_*.jsonl'):
            rows.extend(json.loads(line) for line in segment.read_text().splitlines() if line)
        tail = [row for row in rows if row['payload'].get('objectID') == pending['objectID']]
        self.assertEqual(len(tail), 1, 'panic must follow one synced numbering append')
        number = tail[0]['payload']['_flapjack_ha_task']['number']
        committed = int((self.root/'data/docs/committed_seq').read_text())
        self.assertLess(committed,
                        tail[0]['seq'], 'fault did not leave a durable unapplied tail')
        writer.process.kill(); writer.process.wait()
        resumed = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        # The accepted seed is checked before the intended missing-task RED, so
        # a safety failure cannot be hidden by that regression assertion.
        self.assert_acknowledged_documents(resumed, {seed['objectID']: seed})
        self.wait_settings_published(resumed, number)
        self.assertEqual(api(resumed.base, '/1/indexes/docs/'+pending['objectID']), pending)
        self.restore_matches_acks(resumed, {doc['objectID']: doc for doc in [seed, pending]})

    def test_pipeline4_ha_refuses_peers_with_pipeline_on_and_off(self):
        # Loopback peers are intentionally discarded by NodeConfig. Reserved
        # documentation addresses are valid config and cannot hit a real host.
        for enabled in ('0', '1'):
            for kind, env in [('peers', {'FLAPJACK_PEERS': 'other=https://203.0.113.1:443'}),
                              ('bootstrap', {'FLAPJACK_BOOTSTRAP_PEER': 'https://203.0.113.2:443'})]:
                with self.assertRaisesRegex(RuntimeError, 'HA refuses replication peers'):
                    self.engine(kind + '-' + enabled, promote=False, extra_env={
                        'FLAPJACK_HA_INDEX_IDENTITIES': '{}', 'FLAPJACK_HA_PIPELINE': enabled,
                        'FLAPJACK_REPLICATION_API_KEY': 'local-ha-peer-refusal-test', **env})

    def pipeline_fault(self, phase):
        seed = {'objectID': 'published-seed', 'marker': 'must-survive'}
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        code, raw, _ = self.batch(writer, [seed])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        writer.process.kill(); writer.process.wait()
        upload_hold = self.root/'hold-fault-upload'
        upload_hold.touch()
        writer = self.engine(extra_env={
            'FLAPJACK_HA_PIPELINE': '1',
            'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE': str(upload_hold), 'FLAPJACK_HA_ACK_TIMEOUT_MS': '2000',
            'FLAPJACK_HA_TEST_PANIC_' + phase: '1'})
        ambiguous = {'objectID': 'ambiguous', 'marker': 'whole-task'}
        code, raw, _ = self.batch(writer, [ambiguous])
        self.assertEqual(code, 503, raw)
        self.assertEqual(self.status(writer)['state'], 'needs_rebuild')
        self.assertNotEqual(self.batch(writer, [{'objectID': 'after-hold'}])[0], 200)
        rows = []
        for segment in (self.root/'data/docs/oplog').glob('segment_*.jsonl'):
            rows.extend(json.loads(line) for line in segment.read_text().splitlines() if line)
        tail = [row for row in rows if row['payload'].get('objectID') == 'ambiguous']
        self.assertEqual(len(tail), int(phase == 'APPLY'))
        self.assertTrue(all(entry['payload'].get('objectID') != 'ambiguous'
                            for obj in self.logs() for entry in obj['entries']))
        if phase == 'APPLY':
            writer.process.kill(); writer.process.wait()
            writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
            sentinel = {'objectID': 'after-restart', 'marker': 'published'}
            code, raw, _ = self.batch(writer, [sentinel])
            self.assertEqual(code, 200, raw)
            self.wait_settings_published(writer, json.loads(raw)['taskID'])
            self.restore_matches_acks(writer, {doc['objectID']: doc for doc in [seed, ambiguous, sentinel]})
        else:
            code,raw,headers=request(writer.base+'/1/indexes/docs/query','POST',{'query':''})
            self.assertEqual(code,503,raw)
            self.assertIn('retry-after',{key.lower():value for key,value in headers.items()})
            self.assertTrue(any(entry['payload'].get('body',{}).get('marker') == seed['marker']
                                for obj in self.logs() for entry in obj['entries']))
            writer.process.kill();writer.process.wait()
            shutil.rmtree(self.root/'data')
            restored=self.engine('numbering-panic-restore')
            actual=self.assert_acknowledged_documents(restored,{seed['objectID']:seed})
            self.assertNotIn(ambiguous['objectID'],actual)

    def test_pipeline4_numbering_panic_holds_and_restores_published_seed(self):
        self.pipeline_fault('NUMBERING')

    def test_pipeline4_apply_panic_retains_one_row_and_replays_whole_task(self):
        self.pipeline_fault('APPLY')

    def pipeline_settings_after_apply_failure(self, wait_already_started):
        import concurrent.futures
        import time
        document_gate = self.root/'numbering-received'
        completion_gate = self.root/'settings-wait'
        upload_hold = self.root/'hold-fault-upload'
        upload_hold.touch()
        writer = self.engine(extra_env={
            'FLAPJACK_HA_PIPELINE': '1',
            'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE': str(upload_hold), 'FLAPJACK_HA_ACK_TIMEOUT_MS': '2000',
            'FLAPJACK_HA_TEST_DOCUMENT_GATE': str(document_gate),
            'FLAPJACK_HA_TEST_SETTINGS_COMPLETION_GATE': str(completion_gate),
            'FLAPJACK_HA_TEST_PANIC_APPLY': 'docs'})
        settings_file = self.root/'data/docs/settings.json'
        settings_before = settings_file.read_bytes()
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            document = pool.submit(self.batch, writer, [{'objectID': 'numbered', 'marker': 'ambiguous'}])
            try:
                deadline = time.monotonic()+10
                while not document_gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(), deadline, 'NUMBERING did not receive the operation')
                    time.sleep(.01)
                first = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage': 7})
                while not completion_gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(), deadline, 'settings did not queue behind the document')
                    time.sleep(.01)
                if wait_already_started:
                    completion_gate.with_suffix('.release').write_text('continue\n')
                document_gate.with_suffix('.release').write_text('continue\n')
                while self.status(writer)['state'] != 'needs_rebuild':
                    self.assertLess(time.monotonic(), deadline, 'APPLY failure did not hold the generation')
                    time.sleep(.01)
            finally:
                document_gate.with_suffix('.release').write_text('continue\n')
                completion_gate.with_suffix('.release').write_text('continue\n')
            code, raw, _ = document.result(timeout=10)
            self.assertEqual(code, 503, raw)
            upload_hold.unlink()  # The held docs generation cannot upload; let the healthy index work.
            second = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage': 9}, tenant='second')
            self.wait_settings_published(writer, second['taskID'], 'second', timeout=10)
        self.assertEqual(api(writer.base, '/1/indexes/second/settings')['hitsPerPage'], 9)
        code, raw, _ = request(writer.base+f"/1/indexes/docs/task/{first['taskID']}")
        self.assert_failed_task(code,raw)
        # These are intentional probes of the held, unacknowledged operation.
        # Its one numbered document remains local; no metadata row was numbered.
        rows = []
        for path in (self.root/'data/docs/oplog').glob('segment_*.jsonl'):
            rows.extend(json.loads(line) for line in path.read_text().splitlines() if line)
        self.assertEqual([row['op_type'] for row in rows], ['upsert'])
        self.assertEqual(rows[0]['payload']['objectID'], 'numbered')
        self.assertEqual(self.logs(), [])
        self.assertEqual(json.loads(settings_file.read_text())['hitsPerPage'], 20)
        self.assertEqual(settings_file.read_bytes(), settings_before)
        code, raw, headers = request(writer.base+'/1/indexes/docs/settings')
        self.assertEqual(code, 503, raw)
        self.assertIn('retry-after', {key.lower(): value for key, value in headers.items()})

    def test_pipeline4_queued_settings_finish_after_held_apply_owner_exits(self):
        self.pipeline_settings_after_apply_failure(False)

    def test_pipeline4_waiting_settings_finish_after_held_apply_owner_exits(self):
        self.pipeline_settings_after_apply_failure(True)

    def test_pipeline4_provider_embedder_holds_only_its_own_index_at_startup(self):
        for enabled in ('0','1'):
            folder='provider-isolation-'+enabled
            writer=self.engine(folder,extra_env={'FLAPJACK_HA_PIPELINE':enabled})
            for tenant in ('docs','second'):
                code,raw,_=self.batch(writer,[{'objectID':'kept','marker':tenant}],tenant=tenant)
                self.assertEqual(code,200,raw)
                self.wait_settings_published(writer,json.loads(raw)['taskID'],tenant)
            writer.process.kill();writer.process.wait()
            settings=self.root/folder/'docs/settings.json'
            value=json.loads(settings.read_text()) if settings.exists() else {}
            value['embedders']={'provider':{'source':'openAi','apiKey':'fake-test-only','model':'text-embedding-3-small'}}
            settings.write_text(json.dumps(value))
            resumed=self.engine(folder,promote=False,extra_env={'FLAPJACK_HA_PIPELINE':enabled})
            status=self.status(resumed)
            self.assertEqual(status['state'],'needs_rebuild',status)
            self.assertIn('userProvided',status['held'])
            code,raw,_=self.batch(resumed,[{'objectID':'must-refuse'}]);self.assertEqual(code,503,raw)
            self.assertEqual(api(resumed.base,'/1/indexes/second/kept')['marker'],'second')
            code,raw,_=self.batch(resumed,[{'objectID':'healthy-after','marker':'working'}],tenant='second')
            self.assertEqual(code,200,raw)
            self.wait_settings_published(resumed,json.loads(raw)['taskID'],'second')
            self.assertEqual(api(resumed.base,'/1/indexes/second/healthy-after')['marker'],'working')
            resumed.close()

    def restored_provider_settings_isolation(self, corrupt_local, pipeline="0", views=False, local_settings="{"):
        import hashlib, io, shutil, tarfile
        self.assertFalse(self.store.real_s3, 'archive rewriting is local only')
        self.identities['third'] = self.identities['second'] + '-healthy'
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': pipeline})
        for tenant in ('docs', 'second', 'third'):
            code, raw, _ = self.batch(writer, [{'objectID': 'kept', 'marker': tenant}], tenant=tenant)
            self.assertEqual(code, 200, raw)
            self.wait_settings_published(writer, json.loads(raw)['taskID'], tenant)
        if views:
            task = self.metadata_call(writer, 'PUT', 'settings', {'replicas': ['second-sorted']}, tenant='second')
            self.wait_settings_published(writer, task['taskID'], 'second')
            sidecar = self.root/'data/second-sorted/settings.json'
            sidecar_bytes = sidecar.read_bytes()
        snapshot = api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        code, wire, _ = self.remote(snapshot['key']); self.assertEqual(code, 200)
        code, note_wire, _ = self.remote(snapshot['key']+'.json'); self.assertEqual(code, 200)
        note = json.loads(note_wire)
        code, raw, _ = self.batch(writer, [{'objectID': 'tail', 'marker': 'forces-replay'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        writer.process.kill(); writer.process.wait()
        output = io.BytesIO()
        with tarfile.open(fileobj=io.BytesIO(wire), mode='r:gz') as original, tarfile.open(fileobj=output, mode='w:gz') as altered:
            wrote_settings = False
            for info in original:
                body = original.extractfile(info).read() if info.isfile() else None
                if info.name.removeprefix('./') == 'settings.json':
                    value = json.loads(body)
                    value['embedders'] = {'provider': {'source': 'openAi', 'apiKey': 'fake-test-only', 'model': 'text-embedding-3-small'}}
                    body = json.dumps(value).encode(); info.size = len(body); wrote_settings = True
                altered.addfile(info, io.BytesIO(body) if body is not None else None)
            if not wrote_settings:
                body = json.dumps({'embedders': {'provider': {'source': 'openAi', 'apiKey': 'fake-test-only', 'model': 'text-embedding-3-small'}}}).encode()
                info = tarfile.TarInfo('settings.json'); info.size = len(body)
                altered.addfile(info, io.BytesIO(body))
        wire = output.getvalue(); note['snapshot_sha256'] = hashlib.sha256(wire).hexdigest()
        # Intentionally corrupt this disposable store image, retaining a matching
        # digest so the real settings validation, rather than integrity, refuses it.
        self.assertEqual(self.remote(snapshot['key'], 'PUT', wire)[0], 200)
        self.assertEqual(self.remote(snapshot['key']+'.json', 'PUT', json.dumps(note).encode())[0], 200)
        shutil.rmtree(self.root/'data/docs')
        if corrupt_local:
            settings_file = self.root/'data/second/settings.json'
            if local_settings is None:
                settings_file.unlink(); settings_file.mkdir()
            else:
                settings_file.write_text(local_settings)
        resumed = self.engine(promote=False, extra_env={'FLAPJACK_HA_PIPELINE': pipeline})
        for tenant in (('docs', 'second') if corrupt_local else ('docs',)):
            status = api(resumed.base, '/internal/ha/status?tenant_id='+tenant)
            self.assertEqual(status['state'], 'needs_rebuild', status)
            self.assertTrue(status['held'], status)
            code, raw, _ = self.batch(resumed, [{'objectID': 'must-refuse'}], tenant=tenant)
            self.assertEqual(code, 503, raw)
        self.assertFalse((self.root/'data/docs').exists(), 'a refused restore must not install a partial live copy')
        if views:
            self.assertEqual(sidecar.read_bytes(), sidecar_bytes, 'unreadable primary must not cause a sidecar rewrite or deletion')
        self.assertEqual(api(resumed.base, '/1/indexes/third/kept')['marker'], 'third')
        code, raw, _ = self.batch(resumed, [{'objectID': 'healthy-after', 'marker': 'working'}], tenant='third')
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(resumed, json.loads(raw)['taskID'], 'third')
        self.assertEqual(api(resumed.base, '/1/indexes/third/healthy-after')['marker'], 'working')

    def test_pipeline4_restored_provider_and_corrupt_local_settings_hold_only_their_indexes(self):
        self.restored_provider_settings_isolation(True)

    def test_pipeline4_restored_provider_settings_hold_without_installing_partial_copy(self):
        self.restored_provider_settings_isolation(False)

    def test_pipeline4_restored_provider_and_corrupt_settings_isolation_with_pipeline_on(self):
        self.restored_provider_settings_isolation(True, "1")

    def test_pipeline4_corrupt_primary_with_replica_sidecar_does_not_stop_healthy_index(self):
        self.restored_provider_settings_isolation(True, views=True)

    def test_pipeline4_invalid_userprovided_settings_hold_only_their_index(self):
        self.restored_provider_settings_isolation(True, local_settings=json.dumps({'embedders': {'default': {'source': 'userProvided', 'dimensions': 0}}}))

    def test_pipeline4_unreadable_primary_with_replica_sidecar_does_not_stop_healthy_index(self):
        self.restored_provider_settings_isolation(True, views=True, local_settings=None)


    def test_pipeline_plain_upsert_group_does_not_read_vector_files(self):
      initial=self.vector_engine(extra_env={'FLAPJACK_HA_PIPELINE':'1'});initial.close()
      # Match the established HA vector fixture: embedders are preconfigured,
      # since the HA settings admission policy refuses changing them through PUT.
      path=self.root/'data/docs/settings.json'
      settings=json.loads(path.read_text()) if path.exists() else {}
      settings['embedders']={'default':{'source':'userProvided','dimensions':3}}
      path.write_text(json.dumps(settings))
      writer=self.vector_engine(extra_env={'FLAPJACK_HA_PIPELINE':'1','FLAPJACK_WRITE_QUEUE_BATCH_SIZE':'1'})
      api(writer.base,'/1/indexes/docs/snapshot','POST',{})
      seed={'objectID':'vector-seed','title':'vector-seed','marker':'accepted','_vectors':{'default':[1.,0.,0.]}}
      self.assertEqual(self.vector_batch(writer,[seed])[0],200)
      files=[p for p in (self.root/'data/docs/vectors').rglob('*') if p.is_file()];self.assertTrue(files)
      originals={p:(p.stat().st_mode & 0o777,p.read_bytes()) for p in files}
      backups={p:self.root/('vector-backup-'+str(i)) for i,p in enumerate(files)}
      replaced=[]
      try:
       # A directory in place of a regular file rejects reads even as root.
       # Keep original bytes outside the index and restore before any read proof.
       for p in files:
        p.rename(backups[p]);replaced.append(p);p.mkdir()
       status,body,_=self.batch(writer,[{'objectID':'plain','title':'no-vector','marker':'unrelated'}])
       if status == 200:
        self.wait_settings_published(writer,json.loads(body)['taskID'])
      finally:
       for p in replaced:
        if p.is_dir():p.rmdir()
        backups[p].rename(p)
      same=all(p.read_bytes()==data for p,(_,data) in originals.items())
      if status == 200:
       self.assert_acknowledged_documents(writer,{'vector-seed':{'marker':'accepted'}})
       visible=self.vector_query(writer)
       if 'vector-seed' not in {hit['objectID'] for hit in visible['hits']}:
        self.stop_for_safety('accepted write lost',{'kind':'stored vector','folder':'primary'})
      writer.close()
      # Verify prior acknowledged records and their semantic vector before the
      # desired no-I/O assertion, so an expected refusal cannot hide data loss.
      for folder in ('data','fresh'):
       restored=self.vector_engine(folder,promote=False,extra_env={'FLAPJACK_HA_PIPELINE':'1'})
       self.assert_acknowledged_documents(restored,{'vector-seed':{'marker':'accepted'}})
       result=self.vector_query(restored)
       if 'vector-seed' not in {hit['objectID'] for hit in result['hits']}:
        self.stop_for_safety('accepted write lost',{'kind':'stored vector','folder':folder})
       restored.close()
      self.measurements['unchanged_group_vector_io']={'status':status,'vectorFiles':len(files),'vectorBytes':sum(len(data) for _,data in originals.values()),'bytesUnchanged':same,'acceptedSeedAndVectorOnRestartAndFreshRestore':True,'reason':body.decode()[:1000]}
      self.assertTrue(same,'unchanged group rewrote stored vector bytes')
      self.assertEqual(status,200,'group with no vector effect read an unreadable vector file')

    def test_pipeline_plain_follower_replay_does_not_read_vector_files(self):
        import time
        initial = self.vector_engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        initial.close()
        settings_path = self.root/'data/docs/settings.json'
        settings = json.loads(settings_path.read_text()) if settings_path.exists() else {}
        settings['embedders'] = {'default': {'source': 'userProvided', 'dimensions': 3}}
        settings_path.write_text(json.dumps(settings))
        writer = self.vector_engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        seed = {'objectID': 'vector-seed', 'title': 'vector-seed', 'marker': 'accepted',
                '_vectors': {'default': [1., 0., 0.]}}
        self.assertEqual(self.vector_batch(writer, [seed])[0], 200)
        follower = self.vector_engine('plain-vector-follower', promote=False,
                                     extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        self.wait_document(follower, seed['objectID'], {'marker': 'accepted'})
        self.assertIn(seed['objectID'], {hit['objectID'] for hit in self.vector_query(follower)['hits']})
        files = [p for p in (self.root/'plain-vector-follower/docs/vectors').rglob('*') if p.is_file()]
        self.assertTrue(files)
        originals = {p: p.read_bytes() for p in files}
        backups = {p: self.root/('follower-vector-backup-'+str(i)) for i, p in enumerate(files)}
        replaced = []
        plain = {'objectID': 'plain-replay', 'marker': 'accepted-plain'}
        code, raw = None, b''
        try:
            for p in files:
                p.rename(backups[p]); replaced.append(p); p.mkdir()
            self.assertEqual(self.vector_batch(writer, [plain])[0], 200)
            # Publication on the writer does not mean this follower has replayed
            # that slot. A miss during replay may legitimately answer 503.
            deadline = time.monotonic()+10
            status, body, _ = request(writer.base+'/internal/ha/status?tenant_id=docs', timeout=10)
            self.assertEqual(status, 200, body)
            published_slot = json.loads(body)['last_applied_slot']
            while True:
                remaining = deadline-time.monotonic()
                self.assertGreater(remaining, 0, f'follower did not reach published slot {published_slot}')
                status, body, _ = request(follower.base+'/internal/ha/status?tenant_id=docs', timeout=remaining)
                self.assertEqual(status, 200, body)
                state = json.loads(body)
                self.assertNotEqual(state['state'], 'needs_rebuild', state)
                if state['state'] == 'following' and state['last_applied_slot'] >= published_slot:
                    code, raw, _ = request(follower.base+'/1/indexes/docs/plain-replay')
                    break
                time.sleep(.01)
        finally:
            for p in replaced:
                if p.is_dir():
                    p.rmdir()
                backups[p].rename(p)
        same = all(p.read_bytes() == data for p, data in originals.items())
        if code == 200:
            self.assert_acknowledged_documents(follower, {
                seed['objectID']: {'marker': 'accepted'}, plain['objectID']: plain})
            self.assertIn(seed['objectID'], {hit['objectID'] for hit in self.vector_query(follower)['hits']})
        follower.close()
        # Preserve the accepted-write proof even if replay refused the fault.
        fresh = self.vector_engine('plain-vector-fresh', promote=False,
                                  extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        self.assert_acknowledged_documents(fresh, {
            seed['objectID']: {'marker': 'accepted'}, plain['objectID']: plain})
        if seed['objectID'] not in {hit['objectID'] for hit in self.vector_query(fresh)['hits']}:
            self.stop_for_safety('accepted write lost', {'kind': 'stored vector', 'folder': 'plain-vector-fresh'})
        self.measurements['plain_follower_vector_io'] = {
            'status': code, 'bytesUnchanged': same, 'freshRestoreContainsAcceptedRecordsAndVector': True}
        self.assertTrue(same, 'plain follower replay rewrote vector files')
        self.assertEqual(code, 200, raw)

    def test_pipeline5_settle_writer_barrier_is_supported(self):
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        code, raw, _ = request(writer.base+'/internal/ha/settle/docs', 'POST', {})
        self.assertEqual(code, 200, raw)
        task = json.loads(raw)['taskID']
        self.wait_settings_published(writer, task)
        self.assertEqual(self.logs(), [], 'settle must not invent a log row')

    def test_pipeline5_review_settle_covers_settings_already_answered_200(self):
        self.pipeline5_review_settings_settle('1')

    def test_pipeline5_review_single_stage_settle_covers_settings_already_answered_200(self):
        self.pipeline5_review_settings_settle('0')

    def test_pipeline5_review_settle_does_not_join_another_index_with_the_same_prefix(self):
        import time
        self.identities['second_child'] = self.identities['second']+'-child'
        gate = self.root/'child-settings-handoff'
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1',
            'FLAPJACK_HA_ACK_TIMEOUT_MS': '1500',
            'FLAPJACK_HA_TEST_SETTINGS_HANDOFF_GATE': str(gate)})
        blocker = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage': 7})
        deadline = time.monotonic()+10
        while not gate.with_suffix('.reached').exists():
            self.assertLess(time.monotonic(), deadline, 'settings blocker never reached handoff')
            time.sleep(.01)
        try:
            # The existing background queue is serial: child settings are now
            # accepted behind docs, while second itself has no pending settings.
            child = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage': 8},
                                       tenant='second_child')
            code, raw, _ = request(writer.base+'/internal/ha/settle/second', 'POST', {})
            self.assertEqual(code, 200, 'settle joined a different registration: '+raw.decode())
            self.wait_settings_published(writer, json.loads(raw)['taskID'], tenant='second')
        finally:
            gate.with_suffix('.release').write_text('continue\n')
        self.wait_settings_published(writer, blocker['taskID'])
        self.wait_settings_published(writer, child['taskID'], tenant='second_child')

    def pipeline5_review_settings_settle(self, pipeline):
        import concurrent.futures
        import time
        gate = self.root/'review-settings-handoff'
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': pipeline,
            'FLAPJACK_HA_ACK_TIMEOUT_MS': '1500',
            'FLAPJACK_HA_TEST_SETTINGS_HANDOFF_GATE': str(gate)})
        accepted = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage': 7})
        deadline = time.monotonic()+10
        while not gate.with_suffix('.reached').exists():
            self.assertLess(time.monotonic(), deadline, 'accepted settings never reached handoff')
            time.sleep(.01)
        try:
            code, raw, _ = request(writer.base+'/internal/ha/settle/docs', 'POST', {})
            self.assertEqual(code, 503, 'settle ignored accepted background settings: '+raw.decode())
        finally:
            gate.with_suffix('.release').write_text('continue\n')
        self.wait_settings_published(writer, accepted['taskID'])
        code, raw, _ = request(writer.base+'/internal/ha/settle/docs', 'POST', {})
        self.assertEqual(code, 200, raw)
        self.assertEqual(api(writer.base, '/1/indexes/docs/settings')['hitsPerPage'], 7)

    def test_pipeline5_review_delete_query_match_limit_on_pipeline(self):
        self.delete_query_refuses_above_match_limit('1')

    def test_pipeline5_review_delete_query_rejects_an_unbounded_match_limit(self):
        with self.assertRaisesRegex(RuntimeError, 'FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES'):
            self.engine('unbounded-cap', promote=False,
                        extra_env={'FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES': '100001'})

    def test_pipeline5_review_durable_save_has_no_restart_record_and_follower_recovers(self):
        import concurrent.futures
        import time
        gate = self.root/'durable-save'
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1',
                                      'FLAPJACK_HA_TEST_DOCUMENT_GATE': str(gate)})
        follower = self.engine('durable-follower', promote=False,
            extra_env={'FLAPJACK_HA_PIPELINE': '1', 'FLAPJACK_HA_TEST_PANIC_APPLY': 'docs'})
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(request, writer.base+'/1/indexes/docs', 'POST',
                                  {'objectID': 'durable', 'marker': 'accepted'})
            try:
                deadline = time.monotonic()+15
                while not gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(), deadline, 'Durable admission did not reach NUMBERING')
                    time.sleep(.01)
                records = [p.name for p in (self.root/'data/docs/write_admission').glob('*.json')
                           if p.stem.isdecimal()]
                self.assertEqual(records, [], 'Durable pipeline write retained a restart request')
            finally:
                gate.with_suffix('.release').write_text('continue\n')
            code, raw, _ = pending.result(timeout=15)
            self.assertEqual(code, 201, raw)
            self.wait_settings_published(writer, json.loads(raw)["taskID"])
        deadline = time.monotonic()+15
        while self.status(follower)['state'] != 'needs_rebuild':
            self.assertLess(time.monotonic(), deadline, 'follower did not hold its failed APPLY')
            time.sleep(.01)
        follower.process.kill(); follower.process.wait()
        resumed = self.engine('durable-follower', promote=False,
                              extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        self.assert_acknowledged_documents(resumed, {'durable': {'marker': 'accepted'}})
        self.restore_equals_primary(writer)

    def pipeline5_request_behind_unreceived_document(self, delete_query, settle=False):
        import concurrent.futures
        import time
        gate = self.root/'ordered-document'
        writer = self.engine(extra_env={
            'FLAPJACK_HA_PIPELINE': '1',
            'FLAPJACK_HA_ACK_TIMEOUT_MS': '1500',
            'FLAPJACK_HA_TEST_DOCUMENT_GATE': str(gate)})
        if delete_query:
            configured = self.metadata_call(writer, 'PUT', 'settings',
                                            {'attributesForFaceting': ['brand']})
            self.wait_settings_published(writer, configured['taskID'])
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            prior = pool.submit(self.batch, writer,
                                [{'objectID': 'queued-first', 'brand': 'oak'}])
            try:
                deadline = time.monotonic()+15
                while not gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(), deadline,
                                    'first document did not reach the existing NUMBERING seam')
                    time.sleep(.01)
                suffix = 'deleteByQuery' if delete_query else 'batch'
                body = {'filters': 'brand:oak'} if delete_query else {'requests': []}
                path = '/internal/ha/settle/docs' if settle else '/1/indexes/docs/'+suffix
                code, raw, headers = request(writer.base+path, 'POST', body)
                self.assertEqual(code, 503,
                                 'operation bypassed earlier channel work: '+raw.decode())
                self.assertEqual({k.lower(): v for k,v in headers.items()}.get(
                    'x-flapjack-write-ambiguous'), 'true')
            finally:
                gate.with_suffix('.release').write_text('continue\n')
                prior.result(timeout=15)
        deadline = time.monotonic()+15
        while True:
            rows = [entry for obj in self.logs() for entry in obj['entries']]
            wanted = ['upsert', 'delete'] if delete_query else ['upsert']
            documents = [row for row in rows if row['op_type'] in ('upsert', 'delete')]
            if [row['op_type'] for row in documents] == wanted:
                break
            self.assertLess(time.monotonic(), deadline,
                            'owned operation did not finish after the deadline: '+str(rows))
            time.sleep(.02)
        for number in {row['payload']['_flapjack_ha_task']['number'] for row in documents}:
            self.wait_settings_published(writer, number)
        if delete_query:
            code, raw, _ = request(writer.base+'/1/indexes/docs/deleteByQuery', 'POST',
                                   {'filters': ' OR '.join(['objectID:never-present']*1001)})
            self.assertEqual(code, 400, raw)
            self.assertIn(b'exceeds maximum', raw)
            self.assertTrue(self.status(writer)['writable'], 'invalid filter held its index')
        expected = {} if delete_query else {'queued-first': {'brand': 'oak'}}
        self.assertEqual(set(self.contents(writer)), set(expected))
        self.restore_matches_acks(writer, expected)

    def test_pipeline5_empty_batch_marks_after_earlier_channel_work(self):
        self.pipeline5_request_behind_unreceived_document(False)

    def test_pipeline5_delete_by_query_reads_after_earlier_channel_work(self):
        self.pipeline5_request_behind_unreceived_document(True)

    def test_pipeline5_nonpartial_batch_logs_each_raw_action_in_order(self):
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        code, raw, _ = request(writer.base+'/1/indexes/docs/batch', 'POST', {
            'requests': [
                {'action': 'addObject', 'body': {'objectID': 'A', 'value': 'first'}},
                {'action': 'deleteObject', 'body': {'objectID': 'A'}},
                {'action': 'addObject', 'body': {'objectID': 'A', 'value': 'last'}}]})
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        entries = [entry for obj in self.logs() for entry in obj['entries']]
        self.assertEqual([entry['op_type'] for entry in entries],
                         ['upsert', 'delete', 'upsert'],
                         'HTTP folding erased original channel actions')
        self.assertEqual([entry['payload']['_flapjack_ha_task'] for entry in entries],
                         [{'number': json.loads(raw)['taskID'], 'ordinal': i, 'total': 3,
                           'eligible': True} for i in range(3)])
        self.assert_acknowledged_documents(writer, {'A': {'value': 'last'}})
        self.restore_equals_primary(writer)

    def test_pipeline5_document_has_no_restart_admission_record(self):
        import concurrent.futures
        import time
        gate = self.root/'live-document'
        writer = self.engine(extra_env={
            'FLAPJACK_HA_PIPELINE': '1', 'FLAPJACK_HA_TEST_DOCUMENT_GATE': str(gate)})
        ready = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage': 20})
        self.wait_settings_published(writer, ready['taskID'])
        # The existing worker is positively running before the durable request.
        # Startup admission reconciliation cannot race the assertion below.
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(self.batch, writer, [{'objectID': 'live', 'value': 'one-row'}])
            try:
                deadline = time.monotonic()+15
                while not gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(), deadline, 'document not received')
                    time.sleep(.01)
                records = [path.name for path in (self.root/'data/docs/write_admission').glob('*.json')
                           if path.stem.isdecimal()]
                self.assertEqual(records, [], 'HA document can be re-driven from an admission file')
            finally:
                gate.with_suffix('.release').write_text('continue\n')
                code, raw, _ = pending.result(timeout=15)
                self.assertEqual(code, 200, raw)
                self.wait_settings_published(writer, json.loads(raw)['taskID'])
        self.restore_equals_primary(writer)

    def test_pipeline5_settle_waits_for_earlier_channel_work_with_own_deadline(self):
        self.pipeline5_request_behind_unreceived_document(False, settle=True)

    def test_pipeline5_settle_full_probe_refuses_a_superseded_writer(self):
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1',
                                        'FLAPJACK_HA_POLL_INTERVAL_MS': '600000'})
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'marker': 'kept'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        follower = self.engine('settle-successor', promote=False,
                               extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        self.wait_document(follower, 'seed', {'objectID': 'seed', 'marker': 'kept'})
        code, raw, _ = request(follower.base+'/internal/ha/settle/docs', 'POST', {})
        self.assertEqual(code, 503, raw)
        self.assertEqual(self.promote(follower, 2)[0], 200)
        self.assertTrue(self.status(writer)['writable'], 'background observer saw takeover')
        code, raw, _ = request(writer.base+'/internal/ha/settle/docs', 'POST', {})
        if code == 200:
            self.stop_for_safety('success from a stale writer', {'route': 'settle'})
        self.assertEqual(code, 503, raw)
        self.assertFalse(self.status(writer)['writable'])

    def test_pipeline5_restart_never_redrives_an_unnumbered_document_request(self):
        import concurrent.futures
        import http.client
        import time
        import urllib.error
        gate = self.root/'crash-before-numbering'
        gate.with_suffix('.release').write_text('seed may pass\n')
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1',
                                        'FLAPJACK_HA_TEST_DOCUMENT_GATE': str(gate)})
        code, raw, _ = self.batch(writer, [{'objectID': 'seed', 'marker': 'accepted'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        gate.with_suffix('.release').unlink()
        gate.with_suffix('.reached').unlink()
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(self.batch, writer,
                                  [{'objectID': 'never-numbered', 'marker': 'no-ack'}])
            deadline = time.monotonic()+15
            while not gate.with_suffix('.reached').exists():
                self.assertLess(time.monotonic(), deadline, 'pending request never reached NUMBERING')
                time.sleep(.01)
            writer.process.kill()
            writer.process.wait()
            try:
                result = pending.result(timeout=15)
            except (ConnectionError, http.client.HTTPException, urllib.error.URLError):
                pass
            else:
                self.assertNotEqual(result[0], 200, 'gated request unexpectedly acknowledged')
        reopened = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '1'})
        code, raw, _ = self.batch(reopened, [{'objectID': 'sentinel', 'marker': 'after-restart'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(reopened, json.loads(raw)['taskID'])
        contents = self.assert_acknowledged_documents(reopened, {
            'seed': {'marker': 'accepted'}, 'sentinel': {'marker': 'after-restart'}})
        self.assertNotIn('never-numbered', contents, 'restart re-drove an unnumbered request')
        self.assertFalse(any(entry['payload'].get('objectID') == 'never-numbered'
                             for obj in self.logs() for entry in obj['entries']))

    def test_pipeline5_settle_single_stage_writer_barrier_is_supported(self):
        writer = self.engine(extra_env={'FLAPJACK_HA_PIPELINE': '0'})
        code, raw, _ = request(writer.base+'/internal/ha/settle/docs', 'POST', {})
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        self.assertEqual(self.logs(), [], 'settle must not invent a log row')

    def test_pipeline5_review2_settle_does_not_inherit_another_clients_refusal(self):
        import concurrent.futures
        import time
        gate=self.root/'settle-refused-document'
        joined=self.root/'settle-pending-count'
        gate.with_suffix('.release').write_text('continue')
        writer=self.engine(extra_env={'FLAPJACK_HA_PIPELINE':'1',
            'FLAPJACK_HA_DELETE_BY_QUERY_MAX_MATCHES':'2',
            'FLAPJACK_HA_TEST_DOCUMENT_GATE':str(gate),
            'FLAPJACK_HA_TEST_SETTLE_PENDING_FILE':str(joined),
            'TOKIO_WORKER_THREADS':'4'})
        settings=self.metadata_call(writer,'PUT','settings',{'attributesForFaceting':['brand']})
        self.wait_settings_published(writer,settings['taskID'])
        expected={str(n):{'objectID':str(n),'brand':'oak'} for n in range(3)}
        code,raw,_=self.batch(writer,list(expected.values()));self.assertEqual(code,200,raw)
        self.wait_settings_published(writer,json.loads(raw)['taskID'])
        gate.with_suffix('.reached').unlink(missing_ok=True)
        gate.with_suffix('.release').unlink()
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            refused=pool.submit(request,writer.base+'/1/indexes/docs/deleteByQuery','POST',{'filters':'brand:oak'})
            try:
                deadline=time.monotonic()+20
                while not gate.with_suffix('.reached').exists():
                    self.assertLess(time.monotonic(),deadline,'client write did not reach NUMBERING')
                    time.sleep(.01)
                settle=pool.submit(request,writer.base+'/internal/ha/settle/docs','POST',{})
                while not joined.exists():
                    self.assertLess(time.monotonic(),deadline,'settle did not capture pending tasks')
                    time.sleep(.01)
                self.assertGreater(int(joined.read_text()),0,'refused task missed the settle snapshot')
                gate.with_suffix('.release').write_text('continue')
                write_response=refused.result(timeout=20)
                settle_response=settle.result(timeout=20)
                self.assert_acknowledged_documents(writer,expected)
                self.assertEqual(write_response[0],409,write_response[1])
                self.assertEqual(settle_response[0],200,settle_response[1])
            finally:
                gate.with_suffix('.release').write_text('continue')
        self.restore_equals_primary(writer)
