"""Old-writer fencing and fresh-home move back HTTP proofs."""
import json,shutil,threading,time
from step1_probe import api,request

class MoveBackCases:
    def wait_fenced(self,engine,timeout=8):
        end=time.monotonic()+timeout
        while time.monotonic()<end:
            state=self.status(engine)
            if not state['writable'] and state['held']:return state
            time.sleep(.02)
        self.fail('idle old writer did not fence after takeover')

    def test_idle_old_writer_fences_and_restart_quarantines(self):
        old=self.engine()
        code,raw,_=self.batch(old,[{'objectID':'accepted','marker':'old'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(old,json.loads(raw)['taskID'])
        other=self.engine('other',promote=False)
        self.assertEqual(self.promote(other,2)[0],200)
        self.wait_fenced(old)
        self.assertTrue((self.root/'data/.ha-rebuild-docs.json').exists())
        self.assertEqual(self.batch(old,[{'objectID':'refused'}])[0],503)
        code,raw,_=self.batch(other,[{'objectID':'new','marker':'new'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(other,json.loads(raw)['taskID'])
        old.process.kill();old.process.wait()
        resumed=self.engine(promote=False)
        self.assertEqual(self.status(resumed)['role'],'follower')
        self.assertEqual(self.status(resumed)['promotion_number'],2)
        self.assertFalse((self.root/'data/.ha-rebuild-docs.json').exists())
        self.assertTrue(list((self.root/'.data-ha-quarantine').glob('docs-*')))
        self.assert_acknowledged_documents(resumed,{'accepted':{'marker':'old'},'new':{'marker':'new'}})

    def test_unlogged_old_writer_suffix_is_quarantined_before_restore(self):
        old=self.engine()
        self.assertEqual(self.batch(old,[{'objectID':'accepted','marker':'old'}])[0],200)
        hold=self.root/'hold-uploader';hold.touch()
        old.process.kill();old.process.wait()
        old=self.engine(promote=False,extra_env={'FLAPJACK_HA_ACK_TIMEOUT_MS':'100',
                      'FLAPJACK_HA_TEST_HOLD_UPLOADER_FILE':str(hold)})
        st,_,hdr=self.batch(old,[{'objectID':'accepted','marker':'unconfirmed-overwrite'},{'objectID':'unconfirmed','marker':'local-only'}])
        self.assertEqual(st,503);self.assertEqual(hdr.get('x-flapjack-write-ambiguous'),'true')
        other=self.engine('other',promote=False);self.assertEqual(self.promote(other,2)[0],200)
        self.wait_fenced(old)
        old.process.kill();old.process.wait();hold.unlink()
        resumed=self.engine(promote=False)
        self.assertEqual(self.status(resumed)['role'],'follower')
        self.assertEqual(request(resumed.base+'/1/indexes/docs/unconfirmed')[0],404)
        self.assert_acknowledged_documents(resumed,{'accepted':{'marker':'old'}})

    def test_live_takeover_and_fresh_home_move_back_keeps_all_200s(self):
        old=self.engine();west=self.engine('west',promote=False)
        acks=[];rows=[];stop=threading.Event()
        def traffic(engine,prefix):
            n=0
            while not stop.is_set():
                doc={'objectID':prefix+str(n),'marker':prefix+str(n)}
                try:st,raw,_=self.batch(engine,[doc])
                except OSError:rows.append((prefix,'transport-error',doc));return
                rows.append((prefix,st,doc))
                if st==200:acks.append(doc)
                n+=1
        worker=threading.Thread(target=traffic,args=(old,'old-'));worker.start()
        try:
            time.sleep(.5);self.assertEqual(self.promote(west,2)[0],200);time.sleep(.5)
        finally:stop.set();worker.join(timeout=30)
        self.assertFalse(worker.is_alive())
        self.wait_fenced(old)
        objects=self.logs(include_takeovers=True)
        slot2=next(o['slot'] for o in objects if o['record_type']=='takeover' and o['promotion_number']==2)
        locations={e['payload']['objectID']:o['slot'] for o in objects for e in o['entries']}
        bad=[d['objectID'] for d in acks if locations.get(d['objectID'],slot2)>=slot2]
        if bad:self.stop_for_safety('200 from a stale writer',{'ids':bad})
        self.assertEqual(self.batch(west,[{'objectID':'west-seed','marker':'west'}])[0],200)
        acks.append({'objectID':'west-seed','marker':'west'})
        stop.clear();worker=threading.Thread(target=traffic,args=(west,'west-'));worker.start()
        try:
            time.sleep(.4);home=self.engine('fresh-home',promote=False)
            # A busy fresh follower must become eligible before promotion;
            # it cannot wait for the producer to stop after each replay commit.
            limit=time.monotonic()+5
            while self.status(home)['end_confirmed_at_ms'] is None:
                self.assertLess(time.monotonic(),limit,'fresh home never confirmed a committed End prefix')
                time.sleep(.02)
            self.assertLess(time.time()*1000-self.status(home)['end_confirmed_at_ms'],70000)
            self.assertEqual(self.promote(home,3)[0],200);time.sleep(.5)
        finally:stop.set();worker.join(timeout=30)
        self.assertFalse(worker.is_alive());self.assertFalse(any(st=='transport-error' for _,st,_ in rows));self.wait_fenced(west)
        code,raw,_=self.batch(home,[{'objectID':'home-final','marker':'home'}])
        self.assertEqual(code,200,raw)
        self.wait_settings_published(home,json.loads(raw)['taskID'])
        acks.append({'objectID':'home-final','marker':'home'})
        self.assert_acknowledged_documents(home,{d['objectID']:d for d in acks})
        west.process.kill();west.process.wait();follower=self.engine('west',promote=False)
        self.assertEqual((self.status(follower)['role'],self.status(follower)['promotion_number']),('follower',3))
        self.wait_document(follower,'home-final',{'marker':'home'})
        self.assert_acknowledged_documents(follower,{d['objectID']:d for d in acks})
        self.measurements['local_live_move_back']={'old_200s_at_or_above_takeover':0,'missing_writes':0,
            'refused_writes':sum(st!=200 for _,st,_ in rows)}

    def test_kill_writer_disk_loss_promote_follower_search_keeps_running(self):
        old=self.engine();follower=self.engine('follower',promote=False)
        acks=[];stop=threading.Event();searches=[]
        def traffic():
            n=0
            while not stop.is_set():
                doc={'objectID':f'kill-{n}','marker':f'kill-{n}'}
                try:st,_,_=self.batch(old,[doc])
                except OSError:break
                if st==200:acks.append(doc)
                n+=1
        def search():
            while not stop.is_set():
                try:st,_,_=request(follower.base+'/1/indexes/docs/query','POST',{'query':'','hitsPerPage':0})
                except OSError:st='transport-error'
                searches.append((time.monotonic(),st));time.sleep(.01)
        writer=threading.Thread(target=traffic);reader=threading.Thread(target=search)
        writer.start();reader.start()
        try:
            time.sleep(.6);old.process.kill();old.process.wait();shutil.rmtree(self.root/'data')
            started=time.monotonic();self.assertEqual(self.promote(follower,2)[0],200)
            code,raw,_=self.batch(follower,[{'objectID':'post-kill','marker':'new'}])
            self.assertEqual(code,200,raw)
            self.wait_settings_published(follower,json.loads(raw)['taskID'])
            elapsed=time.monotonic()-started;time.sleep(.3)
        finally:stop.set();writer.join(timeout=30);reader.join(timeout=30)
        self.assertFalse(writer.is_alive());self.assertFalse(reader.is_alive())
        self.assertTrue(searches);self.assertEqual([st for _,st in searches if st!=200],[])
        self.assert_acknowledged_documents(follower,{d['objectID']:d for d in acks}|{'post-kill':{'marker':'new'}})
        self.measurements['local_kill_promote']={'failed_searches':0,'missing_writes':0,'promote_to_first_200_seconds':elapsed,
             'longest_good_search_gap_ms':max((b[0]-a[0])*1000 for a,b in zip(searches,searches[1:]))}
