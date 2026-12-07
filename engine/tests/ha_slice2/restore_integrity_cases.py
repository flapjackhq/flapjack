"""Digest and extraction refusal must leave the live index unpublished."""
import hashlib,io,json,tarfile,time,uuid
import threading
from pathlib import Path
from step1_probe import api,request
class RestoreIntegrityCases:
    def restore_refusal_fixture(self,kind):
        if self.store.real_s3:self.skipTest('malformed archive fixture is local only')
        source=self.engine('source')
        self.assertEqual(self.batch(source,[{'objectID':'retained','marker':'native-valid'}])[0],200)
        snapshot=api(source.base,'/1/indexes/docs/snapshot','POST',{})
        code,wire,_=self.remote(snapshot['key']);self.assertEqual(code,200)
        code,note_wire,_=self.remote(snapshot['key']+'.json');self.assertEqual(code,200)
        note=json.loads(note_wire)
        source.process.kill();source.process.wait()
        if kind=='hash':
            wire+=b'bytes excluded by the original digest'
            reason='snapshot digest mismatch'
        else:
            output=io.BytesIO()
            with tarfile.open(fileobj=io.BytesIO(wire),mode='r:gz') as original,tarfile.open(fileobj=output,mode='w:gz') as altered:
                for info in original:
                    altered.addfile(info,original.extractfile(info) if info.isfile() else None)
                if kind=='link':
                    info=tarfile.TarInfo('escape');info.type=tarfile.SYMTYPE;info.linkname=str(self.root/'outside')
                    altered.addfile(info);reason='unsupported link entry'
                else:
                    info=tarfile.TarInfo('../../../../escaped');body=b'must not be installed';info.size=len(body)
                    altered.addfile(info,io.BytesIO(body));reason='snapshot entry path escapes destination'
            wire=output.getvalue();note['snapshot_sha256']=hashlib.sha256(wire).hexdigest()
        key=f"snapshots/{self.identities['docs']}/{note['cursor']['slot']:020}-9999999999999999999-{uuid.uuid4().hex}.tar.gz"
        note['snapshot_key']=key
        self.assertEqual(self.remote(key,'PUT',wire,{'If-None-Match':'*'})[0],200)
        self.assertEqual(self.remote(key+'.json','PUT',json.dumps(note).encode(),{'If-None-Match':'*'})[0],200)
        sentinel=self.root/'outside';sentinel.write_bytes(b'owned sentinel unchanged')
        engine=self.engine(promote=False,extra_env={'FLAPJACK_HA_INDEX_IDENTITIES':None})
        code,raw,_=self.register(engine,self.registration_body());self.assertEqual(code,202,raw)
        deadline=time.monotonic()+15
        while True:
            state=self.status(engine)
            if state['state']=='needs_rebuild':break
            self.assertLess(time.monotonic(),deadline,state);time.sleep(.02)
        self.assertIn(reason,state['held'],state)
        self.assertFalse(state['writable'])
        self.assertFalse((self.root/'data/docs').exists(),'invalid archive installed a live index')
        self.assertEqual(sentinel.read_bytes(),b'owned sentinel unchanged')
        self.assertFalse((self.root/'escaped').exists())
        self.measurements['restore_refusal_'+kind]={'live_index_installed':False,'reason':reason,'matching_digest':kind!='hash'}

    def test_restore_hash_mismatch_refuses_before_live_install(self):
        self.restore_refusal_fixture('hash')

    def test_restore_matching_hash_link_refuses_before_live_install(self):
        self.restore_refusal_fixture('link')

    def test_restore_matching_hash_traversal_refuses_before_live_install(self):
        self.restore_refusal_fixture('traversal')

    def ahead_snapshot_fixture(self, invalid=None, high_floor=False):
        if self.store.real_s3:
            self.skipTest('archive rewriting is a disposable local-store control')
        folder = 'source-' + (invalid or 'valid')
        writer = self.engine(folder, extra_env={'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        expected = {'anchor': {'objectID': 'anchor', 'counter': 0, 'marker': 'old'}}
        code, raw, _ = self.batch(writer, list(expected.values()))
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        first = api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        code, raw, _ = self.remote(first['key'] + '.json')
        self.assertEqual(code, 200)
        earlier = json.loads(raw)
        if high_floor:
            # A local fixture injection makes skipped remote task numbers exceed
            # the restoring allocator's clock, without rewriting any log object.
            writer.close()
            path = self.root / folder / 'docs/ha-log-state.json'
            journal = json.loads(path.read_text())
            journal['max_task_number'] = 9_000_000_000_000_000
            path.write_text(json.dumps(journal))
            writer = self.engine(folder, extra_env={'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        # More than one 8 MiB replay group. The first whole group is below X.
        for start in range(0, 144, 16):
            docs = [{'objectID': f'row-{i}', 'padding': 'x' * 99000, 'counter': i}
                    for i in range(start, start + 16)]
            code, raw, _ = self.batch(writer, docs)
            self.assertEqual(code, 200, raw)
            self.wait_settings_published(writer, json.loads(raw)['taskID'])
            expected.update((doc['objectID'], doc) for doc in docs)
        code, raw, _ = self.batch(writer, [{'objectID': 'anchor', 'counter': 9, 'marker': 'captured'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        expected['anchor'] = {'objectID': 'anchor', 'counter': 9, 'marker': 'captured'}
        full = api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        self.assertGreaterEqual(full['log_number'] - first['log_number'], 2)
        code, raw, _ = self.remote(full['key'] + '.json')
        self.assertEqual(code, 200)
        note = json.loads(raw)
        contents = note['cursor']['source_seq']
        note['cursor'] = earlier['cursor']
        note['snapshot_key'] = (f"snapshots/{self.identities['docs']}/"
                                f"{note['cursor']['slot']:020}-9999999999999999999-{uuid.uuid4().hex}.tar.gz")
        code, wire, _ = self.remote(full['key'])
        self.assertEqual(code, 200)
        output = io.BytesIO()
        floor_only = high_floor or invalid == 'unconfirmed'
        with tarfile.open(fileobj=io.BytesIO(wire), mode='r:gz') as original, \
             tarfile.open(fileobj=output, mode='w:gz') as altered:
            for info in original:
                body = original.extractfile(info).read() if info.isfile() else None
                name = str(Path(info.name))
                if floor_only and (name == 'oplog' or name.startswith('oplog/')):
                    continue
                if name == 'ha-log-state.json' and high_floor:
                    state = json.loads(body)
                    state['max_task_number'] = 0
                    body = json.dumps(state).encode()
                if name == 'ha-snapshot.json':
                    body = json.dumps(note).encode()
                elif name == 'ha-client-tasks.json' and invalid == 'unconfirmed':
                    # Keep the task metadata consistent so the deliberate
                    # forged watermark reaches the confirmed-tail check.
                    certificates = json.loads(body)
                    certificates['contents'] = contents + 1
                    body = json.dumps(certificates).encode()
                elif name == 'committed_seq' and invalid:
                    value = note['cursor']['source_seq'] - 1 if invalid == 'below' else contents + 1
                    body = str(value).encode()
                if body is not None:
                    info.size = len(body)
                altered.addfile(info, io.BytesIO(body) if body is not None else None)
            if floor_only:
                floor = contents + 1 if invalid == 'unconfirmed' else contents
                body = json.dumps({'version': 1, 'retained_through': floor}).encode()
                info = tarfile.TarInfo('oplog/.retention_floor.json')
                info.size = len(body)
                altered.addfile(info, io.BytesIO(body))
        wire = output.getvalue()
        note['snapshot_sha256'] = hashlib.sha256(wire).hexdigest()
        # The full archive had a higher cursor and would otherwise sort later.
        for key in (first['key'] + '.json', full['key'] + '.json'):
            self.assertIn(self.remote(key, 'DELETE')[0], (200, 204))
        self.assertEqual(self.remote(note['snapshot_key'], 'PUT', wire, {'If-None-Match': '*'})[0], 200)
        self.assertEqual(self.remote(note['snapshot_key'] + '.json', 'PUT', json.dumps(note).encode(),
                                     {'If-None-Match': '*'})[0], 200)
        group_bytes = 0
        first_group_end = note['cursor']['source_seq']
        for obj in self.logs():
            if obj['slot'] <= note['cursor']['slot']:
                continue
            code, raw, _ = self.remote(f"log/{self.identities['docs']}/{obj['slot']:020}")
            self.assertEqual(code, 200)
            self.assertLess(len(raw), 8 * 1024 * 1024)
            if group_bytes + len(raw) > 8 * 1024 * 1024:
                break
            group_bytes += len(raw)
            first_group_end = obj['entries'][-1]['seq']
        self.assertGreater(first_group_end, note['cursor']['source_seq'])
        self.assertLess(first_group_end, contents, 'fixture needs a whole covered replay group')
        return writer, expected, note, contents

    def test_restore_archive_ahead_of_cursor_skips_covered_groups_and_survives_promotion(self):
        writer, expected, note, contents = self.ahead_snapshot_fixture()
        # Make the final replay group cross X; covered updates must not replace
        # the newer captured version of anchor with its historical value.
        code, raw, _ = self.batch(writer, [{'objectID': 'tail', 'marker': 'after-capture'}])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        expected['tail'] = {'objectID': 'tail', 'marker': 'after-capture'}
        fresh = self.engine('ahead-restored', promote=False,
                            extra_env={'FLAPJACK_SNAPSHOT_INTERVAL': '86400'})
        self.assertEqual(set(self.assert_acknowledged_documents(fresh, expected)), set(expected))
        journal = json.loads((self.root / 'ahead-restored/docs/ha-log-state.json').read_text())
        task_numbers = [row['payload']['_flapjack_ha_task']['number'] for obj in self.logs()
                        for row in obj['entries'] if '_flapjack_ha_task' in row['payload']]
        self.assertGreaterEqual(journal['max_task_number'], max(task_numbers))
        self.assertGreater(journal['cursor']['source_seq'], contents)
        self.assertEqual(self.promote(fresh, 2)[0], 200)
        for method, suffix, payload in [
                ('PUT', 'anchor', {'counter': 20, 'marker': 'updated'}),
                ('POST', 'anchor/partial', {'counter': {'_operation': 'Increment', 'value': 2}}),
                ('DELETE', 'row-0', None)]:
            code, raw, _ = request(fresh.base + '/1/indexes/docs/' + suffix, method, payload)
            self.assertEqual(code, 200, raw)
            self.wait_settings_published(fresh, json.loads(raw)['taskID'])
        expected['anchor'] = {'objectID': 'anchor', 'counter': 22, 'marker': 'updated'}
        del expected['row-0']
        self.assertEqual(set(self.assert_acknowledged_documents(fresh, expected)), set(expected))
        api(fresh.base, '/1/indexes/docs/snapshot', 'POST', {})
        third = self.engine('third-copy', promote=False)
        self.assertEqual(set(self.assert_acknowledged_documents(third, expected)), set(expected))
        self.measurements['ahead_restore'] = {'cursor': note['cursor']['source_seq'], 'contents': contents,
            'records_after_promotion': len(expected), 'covered_replay_group': True, 'third_copy_exact': True}

    def test_restore_ahead_covered_rows_raise_task_floor_without_local_frames(self):
        writer, expected, _, _ = self.ahead_snapshot_fixture(high_floor=True)
        highest = max(row['payload']['_flapjack_ha_task']['number'] for obj in self.logs()
                      for row in obj['entries'] if '_flapjack_ha_task' in row['payload'])
        self.assertGreater(highest, 9_000_000_000_000_000)
        writer.close()
        fresh = self.engine('covered-task-floor', promote=False)
        self.assertEqual(set(self.assert_acknowledged_documents(fresh, expected)), set(expected))
        journal = json.loads((self.root / 'covered-task-floor/docs/ha-log-state.json').read_text())
        self.assertGreaterEqual(journal['max_task_number'], highest)
        self.assertEqual(self.promote(fresh, 2)[0], 200)
        code, raw, _ = self.batch(fresh, [{'objectID': 'new-task', 'marker': 'after-restore'}])
        self.assertEqual(code, 200, raw)
        task = json.loads(raw)['taskID']
        self.assertGreater(task, highest)
        self.wait_settings_published(fresh, task)
        self.assertEqual(api(fresh.base, '/1/indexes/docs/new-task')['marker'], 'after-restore')

    def test_restore_ahead_archive_killed_before_replay_restarts_without_live_tree(self):
        writer, expected, _, _ = self.ahead_snapshot_fixture()
        writer.close()
        proxy = self.proxy()
        reached, release = threading.Event(), threading.Event()
        def hold(path):
            reached.set()
            release.wait(15)
        proxy.before_log_get = hold
        env = {'FLAPJACK_HA_INDEX_IDENTITIES': None, 'FLAPJACK_SNAPSHOT_INTERVAL': '86400'}
        copy = self.engine('interrupted', proxy=proxy, promote=False, extra_env=env)
        try:
            self.assertEqual(self.register(copy, self.registration_body())[0], 202)
            self.assertTrue(reached.wait(10), 'restore never reached replay after accepting ahead archive')
            self.assertFalse((self.root / 'interrupted/docs').exists())
            leftovers = list((self.root / 'interrupted').glob('.tmp-ha-restore-*'))
            self.assertTrue(leftovers)
            copy.process.kill()
            copy.process.wait()
        finally:
            release.set()
            proxy.before_log_get = None
        self.assertFalse((self.root / 'interrupted/docs').exists())
        restarted = self.engine('interrupted', promote=False, extra_env=env)
        self.wait_registered(restarted)
        self.assertTrue(all(not path.exists() for path in leftovers))
        self.assertEqual(set(self.assert_acknowledged_documents(restarted, expected)), set(expected))

    def test_restore_archive_below_cursor_and_unconfirmed_contents_are_refused(self):
        for invalid in ['below', 'unconfirmed']:
            with self.subTest(invalid=invalid):
                writer, _, _, _ = self.ahead_snapshot_fixture(invalid)
                writer.close()
                copy = self.engine('invalid-' + invalid, promote=False,
                                   extra_env={'FLAPJACK_HA_INDEX_IDENTITIES': None})
                self.assertEqual(self.register(copy, self.registration_body())[0], 202)
                deadline = time.monotonic() + 15
                while self.status(copy)['state'] != 'needs_rebuild':
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(.02)
                if invalid == 'unconfirmed':
                    self.assertIn('snapshot contents exceed the confirmed log tail', self.status(copy)['held'])
                self.assertFalse((self.root / ('invalid-' + invalid) / 'docs').exists())
                # A distinct namespace for the second specimen.
                self.prefix += '/next'
