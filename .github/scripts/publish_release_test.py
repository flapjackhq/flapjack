"""Offline release-door behavior; no network or publication commands."""
import argparse
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

SOURCE, PUBLIC = 'a'*40, 'b'*40
spec = importlib.util.spec_from_file_location('publish_release', Path(__file__).resolve().parents[2]/'scripts/publish_release.py')
owner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(owner)


class PublishReleaseTests(unittest.TestCase):
    def fixture(self, phase='coordinator-source', execute=False, root=None):
        if root is None:
            temp = tempfile.TemporaryDirectory(); self.addCleanup(temp.cleanup); root=Path(temp.name)
        root=Path(root); (root/'source').mkdir(exist_ok=True); (root/'evidence').mkdir(exist_ok=True)
        args = owner.arguments([SOURCE, '1.0.39', phase, '--execute' if execute else '--rehearse',
            '--go', 'GO-ENGINE-1039-TEST', '--dev-root', str(root/'source'), '--evidence', str(root/'evidence')])
        tools=patch.object(owner.shutil,'which',return_value='/fixture/tool'); tools.start(); self.addCleanup(tools.stop)
        p = owner.Publisher(args); p.calls = []
        p.git = lambda *a, **kw: ('seat/fixture' if a==('rev-parse','--abbrev-ref','HEAD') else SOURCE if a[:1]==('rev-parse',) else 'git@github.com:'+owner.DEV+'.git' if a[0]=='remote' else '')
        p.source_version = lambda: None
        def api(path, pages=False, body=None):
            p.calls.append((path, body))
            if path=='user': return {'login': 'stuartcrobinson'}
            if path.endswith('/git/ref/heads/main'): return {'object': {'sha': SOURCE if 'gridl-dev/' in path else PUBLIC}}
            if '/actions/workflows/' in path and '/runs?' not in path: return {'id': 1}
            if '/actions/workflows/' in path: return [{'workflow_runs': [dict(id=7,head_sha=SOURCE,head_branch='main',event='push',status='completed',conclusion='success',workflow_id=1,run_attempt=2,created_at='2026-12-16')]}]
            if '/attempts/2/jobs?' in path: return [{'jobs': [dict(name='Private main candidate checks / '+n,status='completed',conclusion='success') for n in owner.GATES]}]
            if '/releases?' in path: return [[]]
            return {'permissions': {'push': True, 'pull': True}}
        p.api = api
        return p

    @patch.object(owner.shutil, 'which', return_value='/fixture/tool')
    def test_rehearsal_reads_gates_but_changes_no_file_or_remote(self, _which):
        p = self.fixture(); before = list(p.e.iterdir())
        with patch.object(p, 'cmd', side_effect=AssertionError('unexpected command write')), patch.object(p, 'save', side_effect=AssertionError('receipt write')):
            report = p.run()
        self.assertEqual(list(p.e.iterdir()), before)
        self.assertTrue(report['writes']); self.assertTrue(report['execute'])
        self.assertTrue(any('/attempts/2/jobs?' in path for path, _ in p.calls))
        self.assertTrue(all(body is None for _, body in p.calls))
        with patch.object(owner.subprocess, 'run', return_value=argparse.Namespace(returncode=0,stdout='')), self.assertRaisesRegex(ValueError, 'rehearsal forbids writes'):
            p.cmd(['git','push'], write=True)
        with self.assertRaisesRegex(ValueError, 'rehearsal forbids writes'):
            p.save(p.coord, {})

    def test_restore_rehearsal_leaves_checkout_and_receipt_unchanged(self):
        p=self.fixture('seat-restore',True)
        p.save(p.state,dict(original_commit=SOURCE,original_branch='seat/fixture'))
        before=p.state.read_bytes(); p.a.execute=False; git=p.git
        def checked(*args,write=False):
            self.assertFalse(write,'inverse wrote during rehearsal')
            return git(*args)
        p.git=checked; p.run()
        self.assertEqual(p.state.read_bytes(),before)

    def test_malformed_and_boundary_inputs(self):
        for source, version in [('a'*39,'1.0.39'), ('a'*40,'1.0.39;exit'), ('a'*40,'01.0.39')]:
            with self.subTest(source=source,version=version), self.assertRaises(ValueError):
                owner.arguments([source,version,'coordinator-source','--rehearse','--go','GO-X','--dev-root','/unused','--evidence','/unused'])
        self.assertEqual(owner.arguments(['0'*40,'0.0.0','coordinator-source','--rehearse','--go','GO-X','--dev-root','/unused','--evidence','/unused']).version, '0.0.0')

    @patch.object(owner.shutil, 'which', return_value='/fixture/tool')
    def test_red_gate_and_existing_tag_stop_before_any_write(self, _which):
        for fault in ['gate','tag','release','dirty','moved']:
            p=self.fixture(); api=p.api; git=p.git
            def changed(path, pages=False, body=None):
                result=api(path,pages,body)
                if fault=='gate' and '/attempts/2/jobs?' in path: result[0]['jobs'][0]['conclusion']='failure'
                if fault=='release' and '/releases?' in path: return [[{'tag_name':'v1.0.39'}]]
                if fault=='moved' and path=='repos/'+owner.DEV+'/git/ref/heads/main': result['object']['sha']=PUBLIC
                return result
            p.api=changed
            p.git=lambda *a,**kw: 'dirty' if fault=='dirty' and a[0]=='status' else 'tag' if fault=='tag' and a[0]=='ls-remote' else git(*a,**kw)
            with self.subTest(fault=fault), self.assertRaises(ValueError): p.run()
            self.assertFalse(p.coord.exists())

    @patch.object(owner.shutil, 'which', return_value='/fixture/tool')
    def test_existing_and_dangling_clones_refuse_before_projection(self, _which):
        for dangling in [False,True]:
            p=self.fixture('seat-project',True)
            p.save(p.coord,dict(phase='SOURCE_ACCEPTED',private_ci=[7,2],public_base=PUBLIC))
            if dangling: p.u.symlink_to(p.e/'absent')
            else: p.u.mkdir()
            p.a.execute=False
            with self.subTest(dangling=dangling), self.assertRaisesRegex(ValueError,'clone or seat state already exists'): p.run()

    def test_source_version_reads_manifests_lock_and_changelog(self):
        p=self.fixture(); p.source_version=owner.Publisher.source_version.__get__(p)
        names=['flapjack','flapjack-http','flapjack-replication','flapjack-server','flapjack-ssl']
        for wrong in ['manifest','lock','heading',None]:
            def git(*args):
                path=args[1]
                if path.endswith('Cargo.lock'): return '\n'.join(f'[[package]]\nname="{n}"\nversion="{("1.0.38" if wrong=="lock" else "1.0.39")}"' for n in names)
                if path.endswith('CHANGELOG.md'): return '' if wrong=='heading' else '## [1.0.39] - 2026-12-16'
                return '[package]\nversion="'+('1.0.38' if wrong=='manifest' else '1.0.39')+'"'
            p.git=git
            if wrong:
                with self.subTest(wrong=wrong), self.assertRaises(ValueError): p.source_version()
            else: p.source_version()

    def test_dispatch_binds_cancel_id_before_post_dispatch_read(self):
        p=self.fixture('seat-dispatch',True); p.common=lambda: None; p.prepare=lambda: {'public_main': PUBLIC}
        p.save(p.state, {}); p.local=p.load(p.state); api=p.api
        def dispatch(path,pages=False,body=None):
            if path.endswith('/dispatches'): return {'workflow_run_id':99}
            if path.endswith('/runs/99'):
                self.assertEqual(json.loads(p.state.read_text())['release_run'],99)
                return dict(head_sha=PUBLIC,head_branch='main',event='workflow_dispatch',status='in_progress')
            return api(path,pages,body)
        p.api=dispatch
        result=p.run(); self.assertEqual(result['release_run'],99)
        self.assertTrue(any('release workflow' in target for target in result['writes']))
        p.cmd=lambda argv,**kw: self.assertIn('X-GitHub-Api-Version: 2026-03-10',argv) or '{}'
        owner.Publisher.api(p,'dispatch',body={'ref':'main'})

    @patch.object(owner.shutil, 'which', return_value='/fixture/tool')
    def test_interrupted_projection_can_restore_original_attachment(self, _which):
        for failure in ['fetch','clone']:
            p=self.fixture('seat-project', True); p.save(p.coord, dict(phase='SOURCE_ACCEPTED',private_ci=[7,2],public_base=PUBLIC))
            state={'branch':'seat/fixture'}; calls=[]
            def git(*args,write=False):
                calls.append((args,write))
                if write and args[0]=='fetch' and failure=='fetch': raise ValueError('fetch interrupted')
                if args==('rev-parse','--abbrev-ref','HEAD'): return state['branch']
                if args[0]=='rev-parse': return SOURCE
                if args[0]=='remote': return 'git@github.com:'+owner.DEV+'.git'
                if write and args[0]=='switch': state['branch']='HEAD' if args[1]=='--detach' else args[1]
                return ''
            p.git=git; p.cmd=lambda *a,**kw: (_ for _ in ()).throw(ValueError('clone interrupted'))
            with self.subTest(failure=failure), self.assertRaisesRegex(ValueError,failure+' interrupted'): p.run()
            self.assertTrue(p.state.exists())
            if failure=='fetch': self.assertFalse(any(a[0]=='switch' for a,_ in calls))
            p.a.phase='seat-restore'; p.run()
            self.assertEqual(state['branch'],'seat/fixture')


if __name__=='__main__': unittest.main()
