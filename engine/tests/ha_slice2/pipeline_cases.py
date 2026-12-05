"""Temporary two-stage HA path: explicit opt-in, no early acknowledgement."""
import json
import shutil
from step1_probe import api, request


class PipelineCases:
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
        writer = self.engine(extra_env={
            'FLAPJACK_HA_PIPELINE': '1', 'FLAPJACK_HA_ACK_TIMEOUT_MS': '2000',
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
        writer = self.engine(extra_env={
            'FLAPJACK_HA_PIPELINE': '1', 'FLAPJACK_HA_ACK_TIMEOUT_MS': '2000',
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
            second = self.metadata_call(writer, 'PUT', 'settings', {'hitsPerPage': 9}, tenant='second')
            self.wait_settings_published(writer, second['taskID'], 'second', timeout=10)
        self.assertEqual(api(writer.base, '/1/indexes/second/settings')['hitsPerPage'], 9)
        code, raw, _ = request(writer.base+f"/1/indexes/docs/task/{first['taskID']}")
        self.assertEqual(code, 500, raw)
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
            deadline = time.monotonic()+10
            while time.monotonic() < deadline:
                code, raw, _ = request(follower.base+'/1/indexes/docs/plain-replay')
                if code != 404:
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
