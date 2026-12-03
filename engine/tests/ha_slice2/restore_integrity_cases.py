"""Digest and extraction refusal must leave the live index unpublished."""
import hashlib,io,json,tarfile,time,uuid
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
