"""Execute release failure/recovery states offline; subprocess death is real."""
import base64
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest.mock import patch
import publish_release_test as shared
from first_hop_workflow_test import run_block, tiers

owner, SOURCE, PUBLIC = shared.owner, shared.SOURCE, shared.PUBLIC
CANDIDATE, MOVED = 'c'*40, 'd'*40


class ReleaseRecoveryTests(unittest.TestCase):
    fixture = shared.PublishReleaseTests.fixture

    def dispatch_fixture(self, root=None):
        p=self.fixture('seat-dispatch',True,root); p.head=PUBLIC; p.login='stuartcrobinson'; p.hidden=False; p.die=False; p.writes=[]
        remote=p.e/'fake-remote.json'
        if not remote.exists(): remote.write_text('[]')
        r=dict(phase='MAIN_ACCEPTED',private_ci=[7,2],candidate=CANDIDATE,candidate_pr=72,candidate_ci=[8,2],public_main=PUBLIC,public_main_ci=[8,2],public_base=PUBLIC)
        if not p.coord.exists(): p.save(p.coord,r)
        if not p.state.exists(): p.save(p.state,dict(original_commit=SOURCE,original_branch='seat/fixture'))
        api=p.api
        def request(path,pages=False,body=None):
            if path=='user': return {'login':p.login}
            if path.endswith('/dispatches'):
                self.assertTrue(p.a.execute,'POST during rehearsal'); p.writes.append('POST')
                rows=json.loads(remote.read_text()); token=body['inputs'].get('dispatch_token','missing')
                rows.append(dict(id=99,head_sha=p.head,head_branch='main',event='workflow_dispatch',workflow_id=3,status='in_progress',display_title=f'Release 1.0.39 [{token}]'))
                remote.write_text(json.dumps(rows))
                if p.die: os._exit(23)
                return {'workflow_run_id':99}
            if '/actions/workflows/release.yml/runs?' in path: return [{'workflow_runs':[] if p.hidden else json.loads(remote.read_text())}]
            if path.endswith('/actions/workflows/release.yml'): return {'id':3}
            if path.endswith('/actions/runs/99'): return json.loads(remote.read_text())[0]
            if '/actions/workflows/ci.yml/runs?' in path:
                source=CANDIDATE if 'public-candidate/' in path else PUBLIC
                return [{'workflow_runs':[dict(id=8,head_sha=source,head_branch=p.branch if source==CANDIDATE else 'main',event='push',status='completed',conclusion='success',workflow_id=2,run_attempt=2,created_at='2026-12-16')]}]
            if path.endswith('/actions/workflows/ci.yml'): return {'id':2}
            if '/actions/runs/8/attempts/' in path: return [{'jobs':[dict(name=n,status='completed',conclusion='success') for n in owner.GATES]}]
            if '/git/commits/' in path: return {'tree':{'sha':'e'*40}}
            if '/contents/.debbie/sync_manifest.json' in path: return {'encoding':'base64','content':base64.b64encode(json.dumps({'dev_sha':SOURCE}).encode()).decode()}
            return api(path,pages,body)
        p.api=request
        def command(argv,write=False,**kwargs):
            if write:
                self.assertTrue(p.a.execute,'command write during rehearsal'); p.writes.append(argv)
                self.assertEqual(argv,['gh','run','cancel','99','-R',owner.PUB]); return ''
            if argv[:3]==['gh','pr','view']: return json.dumps(dict(number=72,headRefOid=CANDIDATE,headRefName=p.branch,baseRefName='main',state='OPEN' if p.a.phase=='coordinator-merge' else 'MERGED',mergeCommit={'oid':PUBLIC}))
            raise AssertionError('unexpected command')
        p.cmd=command
        return p

    @patch.object(owner.shutil,'which',return_value='/fixture/tool')
    def test_mismatched_head_is_cancelled_and_refused_and_inverse_accepts_it(self,_tools):
        p=self.dispatch_fixture(); p.head=MOVED
        with self.assertRaisesRegex(ValueError,'source'): p.run()
        self.assertIn(['gh','run','cancel','99','-R',owner.PUB],p.writes)
        p.a.phase='seat-cancel'; p.run()
        self.assertEqual(p.writes.count(['gh','run','cancel','99','-R',owner.PUB]),2)
        remote=p.e/'fake-remote.json'; rows=json.loads(remote.read_text()); rows[0]['display_title']='another dispatch'; remote.write_text(json.dumps(rows)); p.writes.clear()
        with self.assertRaisesRegex(ValueError,'binding differs'): p.run()
        self.assertEqual(p.writes,[])

    @patch.object(owner.shutil,'which',return_value='/fixture/tool')
    def test_wrong_owner_or_access_refuses_both_inverses_before_writes(self,_tools):
        for phase in ['seat-restore','seat-cancel']:
            for fault in ['owner','push','pull']:
                p=self.dispatch_fixture(); p.run(); p.a.phase=phase; p.writes.clear(); api=p.api
                if fault=='owner': p.login='another-account'
                else:
                    p.api=lambda path,**kw: {'permissions':{'push':False,'pull':False}} if path=='repos/'+(owner.PUB if fault=='push' else owner.DEV) else api(path,**kw)
                git=p.git
                p.git=lambda *args,write=False: self.assertFalse(write,'checkout before owner/access refusal') or git(*args)
                with self.subTest(phase=phase,fault=fault), self.assertRaisesRegex(ValueError,'owner|access'): p.run()
                self.assertEqual(p.writes,[])

    @patch.object(owner.shutil,'which',return_value='/fixture/tool')
    def test_death_after_post_recovers_even_wrong_head_without_second_post(self,_tools):
        for head in [PUBLIC,MOVED]:
            p=self.dispatch_fixture(); root=p.e.parent
            child=subprocess.run([sys.executable,__file__,'--die-after-post',str(root),head],capture_output=True,text=True,timeout=10)
            self.assertEqual(child.returncode,23,child.stderr)
            state=json.loads(p.state.read_text()); self.assertIn('dispatch_token',state); self.assertNotIn('release_run',state)
            p.hidden=True
            with self.assertRaisesRegex(ValueError,'not visible'): p.run()
            self.assertEqual(json.loads(p.state.read_text())['dispatch_token'],state['dispatch_token'])
            p.hidden=False
            if head==MOVED:
                with self.assertRaisesRegex(ValueError,'source'): p.run()
                self.assertIn(['gh','run','cancel','99','-R',owner.PUB],p.writes)
            else: self.assertEqual(p.run()['release_run'],99)
            self.assertEqual(json.loads(p.state.read_text())['release_run'],99)
            with self.assertRaisesRegex(ValueError,'already dispatched'): p.run()
            self.assertEqual(len(json.loads((p.e/'fake-remote.json').read_text())),1)
            self.assertNotIn('POST',p.writes)

    @patch.object(owner.shutil,'which',return_value='/fixture/tool')
    def test_interrupted_receipt_and_delayed_visibility_keep_cancel_available(self,_tools):
        p=self.dispatch_fixture(); p.die=False
        intent=dict(p.load(p.state),dispatch_token='f'*32,release_source=PUBLIC); p.save(p.state,intent)
        p.hidden=True
        with self.assertRaisesRegex(ValueError,'not visible'): p.run()
        run=dict(id=99,head_sha=MOVED,head_branch='main',event='workflow_dispatch',workflow_id=3,status='in_progress',display_title='Release 1.0.39 ['+'f'*32+']')
        (p.e/'fake-remote.json').write_text(json.dumps([run])); p.hidden=False
        pending=p.state.with_name(p.state.name+'.next'); pending.write_text('partial receipt')
        with self.assertRaisesRegex(ValueError,'run 99 recovered'): p.run()
        p.a.phase='seat-cancel'; p.run()
        self.assertEqual(pending.read_text(),'partial receipt'); self.assertEqual(p.writes,[['gh','run','cancel','99','-R',owner.PUB]])

    @patch.object(owner.shutil,'which',return_value='/fixture/tool')
    def test_projection_merge_and_dispatch_rehearsals_do_not_write(self,_tools):
        for phase,state in [('seat-project','SOURCE_ACCEPTED'),('coordinator-merge','CANDIDATE_ACCEPTED'),('seat-dispatch','MAIN_ACCEPTED')]:
            p=self.dispatch_fixture(); r=json.loads(p.coord.read_text()); r['phase']=state; p.save(p.coord,r)
            if phase=='seat-project': p.state.unlink()
            p.a.phase=phase; p.a.execute=False; git=p.git
            p.git=lambda *args,write=False: self.assertFalse(write,'git write during rehearsal') or git(*args)
            before={f.name:f.read_bytes() for f in p.e.iterdir()}
            p.run(); self.assertEqual(p.writes,[]); self.assertEqual(before,{f.name:f.read_bytes() for f in p.e.iterdir()})

    def test_workflow_refuses_unaccepted_source_before_checkout(self):
        workflow=(Path(__file__).resolve().parents[2]/'.github/workflows/release.yml').read_text()
        jobs=tiers._jobs_from_workflow(workflow); title='Refuse unaccepted release source'
        self.assertIn(title,jobs['validate_release_version'])
        self.assertLess(jobs['validate_release_version'].index(title),jobs['validate_release_version'].index('actions/checkout'))
        self.assertIn('run-name: Release ${{ inputs.version }} [${{ inputs.dispatch_token }}]',workflow)
        for step in re.split(r'(?m)^      - ',workflow):
            if step.startswith('uses: actions/checkout@'): self.assertIn('          ref: ${{ github.sha }}',step)
        script=run_block(jobs['validate_release_version'],title)
        for expected,actual,token,code in [(PUBLIC,PUBLIC,'f'*32,0),(PUBLIC,MOVED,'f'*32,1),(PUBLIC[:-1],PUBLIC,'f'*32,1),('',PUBLIC,'f'*32,1),(PUBLIC,PUBLIC,'f'*31,1)]:
            with tempfile.TemporaryDirectory() as folder:
                result=subprocess.run(['bash','-c',script],cwd=folder,env=dict(os.environ,EXPECTED_SOURCE=expected,ACTUAL_SOURCE=actual,DISPATCH_TOKEN=token),capture_output=True,text=True)
                self.assertEqual(result.returncode,code,result.stderr); self.assertEqual(list(Path(folder).iterdir()),[])


if __name__=='__main__':
    if len(sys.argv)==4 and sys.argv[1]=='--die-after-post':
        with patch.object(owner.shutil,'which',return_value='/fixture/tool'):
            p=ReleaseRecoveryTests().dispatch_fixture(Path(sys.argv[2])); p.head=sys.argv[3]; p.die=True; p.run()
    else: unittest.main()
