"""Real local writer-lock and snapshot-boundary reliability proofs."""
import json
import os
import threading
from step1_probe import api, request


class ReliabilityCases:
    def test_local_store_case_prefixes_survive_collection_pressure(self):
        if self.store.real_s3:self.skipTest('local collection-capacity fixture only')
        cases=[self.store.case(self._testMethodName+'-namespace-'+str(number)) for number in range(180)]
        self.assertEqual({bucket for bucket,_ in cases},{self.bucket})
        self.assertEqual(len({prefix for _,prefix in cases}),180)
        for bucket,prefix in (cases[0],cases[-1]):
            code,_,_=self.store.request('/'+bucket+'/'+prefix+'/control','PUT',prefix.encode(),{'If-None-Match':'*'})
            self.assertEqual(code,200)
            self.assertEqual(self.store.request('/'+bucket+'/'+prefix+'/control')[1],prefix.encode())
        writer=self.engine()
        doc={'objectID':'retained','marker':'prefix-isolated'}
        self.assertEqual(self.batch(writer,[doc])[0],200)
        self.restore_matches_acks(writer,{doc['objectID']:doc})
        self.measurements['local_collection_capacity']={'logical_cases':180,'buckets':1,'restored_documents':1}

    def _native_lock_write(self, method, seeded=False, enabled=True, checkpoint=False):
        if os.name != 'posix':
            self.skipTest('native writer-lock proof requires POSIX flock')
        import fcntl
        env={'FLAPJACK_HA_INDEX_IDENTITIES': json.dumps({'docs': self.identities['docs']})}
        engine=self.engine(enabled=enabled, extra_env=env)
        if not enabled:
            code,raw,_=self.batch(engine,[{'objectID':'seed'}]);self.assertEqual(code,200,raw)
            self.wait_settings_published(engine,json.loads(raw)['taskID'])
            engine.close()
            engine=self.engine(enabled=False)
        if seeded:
            code,raw,_=self.batch(engine,[{'objectID':'seed','marker':'previously-accepted'}]);self.assertEqual(code,200,raw)
            self.wait_settings_published(engine,json.loads(raw)['taskID'])
            api(engine.base,'/1/indexes/docs/snapshot','POST',{})
            # Captures leave the live writer open. Restart the same durable
            # tree before injecting a lock into the next cold writer open.
            engine.close()
            engine=self.engine(promote=False,extra_env=env)
        with (self.root/'data/docs/.tantivy-writer.lock').open('a') as lock:
            fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
            if method=='BATCH':
                code,raw,headers=self.batch(engine,[{'objectID':'locked','marker':'unacknowledged'}])
            else:
                code,raw,headers=request(engine.base+'/1/indexes/docs/locked',method,
                    {'marker':'unacknowledged'} if method=='PUT' else None)
            self.assertEqual(code,503 if enabled else 500,raw)
            headers={key.lower():value for key,value in headers.items()}
            if enabled:
                self.assertEqual(headers.get('retry-after'),'1')
                self.assertEqual(json.loads(raw)['status'],503)
                if method!='BATCH':self.assertIn('taskID',json.loads(raw))
            else:self.assertNotIn('retry-after',headers)
        if not enabled:return
        if checkpoint:
            code,raw,_=request(engine.base+'/1/indexes/docs/snapshot','POST',{})
            self.assertEqual(code,200,raw)
        code,raw,_=self.batch(engine,[{'objectID':'retry','marker':'accepted'}]);self.assertEqual(code,200,raw)
        self.wait_settings_published(engine,json.loads(raw)['taskID'])
        expected={'retry':{'marker':'accepted'}}
        if seeded:expected['seed']={'marker':'previously-accepted'}
        self.assert_acknowledged_documents(engine,expected)
        if seeded:self.restore_equals_primary(engine)

    def test_ha_native_writer_lock_is_retryable(self):
        self._native_lock_write('BATCH')

    def test_ha_put_native_lock_retryable(self):
        self._native_lock_write('PUT')

    def test_ha_delete_native_lock_retryable(self):
        self._native_lock_write('DELETE')

    def test_ha_put_lock_retry_preserves_previous_ack_restore(self):
        self._native_lock_write('PUT',seeded=True)

    def test_ha_delete_lock_retry_preserves_previous_ack_restore(self):
        self._native_lock_write('DELETE',seeded=True)

    def test_ha_native_lock_recovery_allows_checkpoint_before_retry(self):
        self._native_lock_write('PUT',seeded=True,checkpoint=True)

    def test_ordinary_put_native_lock_keeps_response(self):
        self._native_lock_write('PUT',enabled=False)

    def test_ordinary_delete_native_lock_keeps_response(self):
        self._native_lock_write('DELETE',enabled=False)

    def test_ha_repeated_batch_while_native_lock_held_is_retryable(self):
        import fcntl
        engine=self.engine(extra_env={'FLAPJACK_HA_INDEX_IDENTITIES':json.dumps({'docs':self.identities['docs']})})
        with (self.root/'data/docs/.tantivy-writer.lock').open('a') as lock:
            fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
            for number in range(3):
                code,raw,headers=self.batch(engine,[{'objectID':'locked-'+str(number),'marker':'unacknowledged'}])
                self.assertEqual(code,503,(number,raw))
                self.assertEqual({k.lower():v for k,v in headers.items()}.get('retry-after'),'1')
        self.assertEqual(self.batch(engine,[{'objectID':'retry','marker':'accepted'}])[0],200)
        self.assert_acknowledged_documents(engine,{'retry':{'marker':'accepted'}})
        self.restore_equals_primary(engine)

    def test_ha_storage_inventory_during_runtime_restore_download(self):
        writer=self.engine('writer')
        self.assertEqual(self.batch(writer,[{'objectID':'one','marker':'kept'}])[0],200)
        api(writer.base,'/1/indexes/docs/snapshot','POST',{})
        proxy=self.proxy()
        follower=self.engine('restoring',proxy=proxy,promote=False,extra_env={'FLAPJACK_HA_INDEX_IDENTITIES':json.dumps({'second':self.identities['second']})})
        original=self.store.request;entered,release=threading.Event(),threading.Event()
        def hold(path,method='GET',body=None,headers=None):
            if method=='GET' and path.split('?',1)[0].endswith('.tar.gz'):
                entered.set()
                if not release.wait(20):raise TimeoutError('restore download not released')
            return original(path,method,body,headers)
        self.store.request=hold
        try:
            self.assertEqual(self.register(follower,self.registration_body())[0],202)
            self.assertTrue(entered.wait(10),'runtime restore did not download its snapshot')
            for _ in range(5):
                code,raw,_=request(follower.base+'/internal/storage')
                self.assertEqual(code,200,raw)
                tenants=json.loads(raw)['tenants']
                self.assertEqual([(x['id'],x['doc_count']) for x in tenants],[('second',0)])
        finally:release.set();self.store.request=original
        self.wait_registered(follower)
        self.assert_acknowledged_documents(follower,{'one':{'marker':'kept'}})
        tenants=api(follower.base,'/internal/storage')['tenants']
        self.assertEqual([(x['id'],x['doc_count']) for x in tenants],[('docs',1),('second',0)])
