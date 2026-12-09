"""Exercise the real gate's finalization without allocating the 3 GiB fixture."""
import ast
from pathlib import Path
from types import SimpleNamespace
import unittest


ROOT = Path(__file__).resolve().parents[2]
GATE = ROOT / "engine/tests/large_ha_nightly/snapshot_gate.py"


def timing_scope(test, scope):
    """Supply the real gate dependency to isolated executable fragments."""
    import importlib.util
    import tempfile
    import weakref
    directory = tempfile.TemporaryDirectory(prefix='gate-phase-controls-')
    path = GATE.with_name('phase_timing.py')
    spec = importlib.util.spec_from_file_location('gate_phase_timing', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    scope['timings'] = module.PhaseTimings(Path(directory.name) / 'phase-timings.jsonl')
    test.addCleanup(weakref.finalize(scope['timings'], directory.cleanup))
    return scope


class HardSeedInputTests(unittest.TestCase):
    def parse(self, *arguments):
        import argparse
        import sys
        from unittest.mock import patch
        tree = ast.parse(GATE.read_text())
        first = next(i for i, node in enumerate(tree.body) if isinstance(node, ast.Assign)
                     and any(isinstance(t, ast.Name) and t.id == "P" for t in node.targets))
        last = next(i for i, node in enumerate(tree.body) if isinstance(node, ast.Assign)
                    and any(isinstance(t, ast.Name) and t.id == "A" for t in node.targets))
        scope = {"argparse":argparse,"Path":Path}
        with patch.object(sys, "argv", ["snapshot_gate", "release/flapjack", "--output", "result", "--scenario", "replace", *arguments]):
            exec(compile(ast.Module(body=tree.body[first:last+1], type_ignores=[]), str(GATE), "exec"), timing_scope(self, scope))
        return scope["A"]

    def test_prepare_one_fixed_hard_seed(self):
        args = self.parse("--prepare-seed", "/fixtures/hard-seed-v1")
        self.assertEqual(args.prepare_seed, Path("/fixtures/hard-seed-v1"))

    def test_reuse_the_same_seed(self):
        args = self.parse("--seed-fixture", "/fixtures/hard-seed-v1")
        self.assertEqual(args.seed_fixture, Path("/fixtures/hard-seed-v1"))

    def test_select_typical_and_largest_legal_profiles(self):
        for profile in ('T', 'L'):
            args = self.parse('--fixture', profile, '--prepare-seed', '/fixtures/product-' + profile)
            self.assertEqual(args.fixture, profile)


class FixedSeedTransportTests(unittest.TestCase):
    def module(self, name):
        import importlib.util
        path = ROOT / "engine/tests/large_ha_nightly" / (name + ".py")
        spec = importlib.util.spec_from_file_location(name, path)
        module = importlib.util.module_from_spec(spec)
        import sys
        from unittest.mock import patch
        with patch.object(sys, 'path', [str(path.parent), *sys.path]):
            spec.loader.exec_module(module)
        return module

    def store(self):
        import contextlib
        import http.server
        import threading
        from urllib.parse import parse_qs, unquote, urlsplit
        from urllib.request import urlopen
        from xml.sax.saxutils import escape

        @contextlib.contextmanager
        def serve():
            objects = {"ha-runs/fixed/gate/snapshots/archive": b"archive" * 40000,
                       "ha-runs/fixed/gate/log/0001": b"exact log bytes"}
            class Handler(http.server.BaseHTTPRequestHandler):
                def log_message(self, *_args): pass
                def do_GET(self):
                    parsed = urlsplit(self.path)
                    if parsed.query:
                        keys = sorted(objects)
                        second = "continuation-token" in parse_qs(parsed.query)
                        keys = keys[1:] if second else keys[:1]
                        body = ('<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">' +
                                ''.join('<Contents><Key>' + escape(key) + '</Key></Contents>' for key in keys) +
                                '<IsTruncated>' + ('false' if second else 'true') + '</IsTruncated>' +
                                ('' if second else '<NextContinuationToken>next</NextContinuationToken>') +
                                '</ListBucketResult>').encode()
                    else:
                        body = objects[unquote(parsed.path).split('/', 2)[2]]
                    self.send_response(200);self.send_header('Content-Length',str(len(body)));self.end_headers();self.wfile.write(body)
                def do_PUT(self):
                    key = unquote(urlsplit(self.path).path).split('/', 2)[2]
                    objects[key] = self.rfile.read(int(self.headers['Content-Length']))
                    self.send_response(200);self.send_header('Content-Length','0');self.end_headers()
            server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
            thread = threading.Thread(target=server.serve_forever, daemon=True);thread.start()
            endpoint = 'http://127.0.0.1:' + str(server.server_port)
            def request(path):
                with urlopen(endpoint + path) as response:
                    return response.status, response.read(), {}
            store = SimpleNamespace(real_s3=False,bucket='seed-bucket',run_prefix='ha-runs/fixed',
                                    endpoint=endpoint,request=request,case=lambda _name: None)
            try:yield store, objects
            finally:server.shutdown();server.server_close();thread.join()
        return serve()

    def metadata(self):
        # Transport-only fixture: these numbers test the minimum-shape guard,
        # not an engine measurement or a real 3 GiB archive.
        return {'scenario':'replace','fixture':'T','snapshotKey':'ha-runs/fixed/gate/snapshots/archive',
                'recordJsonBytes':{'min':2048,'max':2048},
                'productionDefaults':{'recordLimitOverride':False,'mergeOverride':False},
                'settings':{'searchableAttributes':['title','description','details'],
                            'attributesForFaceting':['brand','department']},
                'diskShape':{'segments':110,'selectedBytes':3*1024**3}}

    def test_fixed_seed_replays_every_object_byte_and_checksums_it(self):
        import tempfile
        from unittest.mock import patch
        fixture = self.module('seed_fixture')
        # This unit tests transport, not a physical 3 GiB snapshot; format and
        # hard-shape rejection are exercised independently below.
        with self.store() as (store, objects), tempfile.TemporaryDirectory() as directory, patch.object(fixture, 'snapshot_shape', return_value=self.metadata()['diskShape']):
            expected = dict(objects)
            path = Path(directory) / 'fixed'
            saved = fixture.retain_seed(path, store, self.metadata())
            self.assertEqual(saved['objectBytes'], sum(map(len, expected.values())))
            objects.clear()
            metadata, checksum = fixture.restore_seed(path, store, 'replace', 'T')
            self.assertEqual(objects, expected)
            self.assertEqual(checksum, saved['fixtureSha256'])
            self.assertEqual(metadata['snapshotSha256'], saved['snapshotSha256'])
            (path / 'objects/0').write_bytes(b'changed')
            objects.clear()
            with self.assertRaisesRegex(ValueError, 'checksum'):
                fixture.restore_seed(path, store, 'replace', 'T')
            self.assertEqual(objects, {}, 'validate the whole fixture before any PUT')

    def test_inflated_live_shape_cannot_qualify_a_compacted_archive(self):
        import io
        import json
        import tarfile
        import tempfile
        fixture = self.module('seed_fixture')
        data=io.BytesIO();segment='a'*32
        with tarfile.open(fileobj=data,mode='w:gz') as archive:
            members={'meta.json':json.dumps({'segments':[{'segment_id':segment,'deletes':None}]}).encode(),
                     'committed_seq':b'32',segment+'.999.del':b'orphan'*10}
            members.update({segment+'.'+extension:b'x'*10 for extension in ActiveSegmentByteTests.extensions})
            for name,body in members.items():
                entry=tarfile.TarInfo('./'+name);entry.size=len(body);archive.addfile(entry,io.BytesIO(body))
        with self.store() as (store,objects),tempfile.TemporaryDirectory() as directory:
            objects[self.metadata()['snapshotKey']]=data.getvalue()
            archive_path=Path(directory)/'tiny.tar.gz';archive_path.write_bytes(data.getvalue())
            self.assertEqual(fixture.snapshot_shape(archive_path),{'segments':1,'selectedBytes':60,'committedSeq':'32','docstoreBlockBytes':None})
            path=Path(directory)/'must-not-exist'
            with self.assertRaisesRegex(ValueError,'3 GiB'):
                fixture.retain_seed(path,store,self.metadata())
            self.assertFalse(path.exists())

    def test_normally_merged_seed_keeps_the_engine_segment_count(self):
        import tempfile
        from unittest.mock import patch
        fixture = self.module('seed_fixture')
        with self.store() as (store, _objects), tempfile.TemporaryDirectory() as directory:
            metadata = self.metadata();metadata['diskShape']['segments'] = 34
            path = Path(directory) / 'merged'
            with patch.object(fixture, 'snapshot_shape', return_value=metadata['diskShape']):
                saved = fixture.retain_seed(path, store, metadata)
            self.assertEqual(saved['diskShape']['segments'], 34)

    def test_anonymous_peak_does_not_include_file_cache(self):
        import tempfile
        import threading
        from unittest.mock import patch
        module = self.module('memory_samples')
        rows = [{'anon':100,'file':900,'mergeThreads':[{}], 'utc':'first'},
                {'anon':200,'file':50,'mergeThreads':[{}]*4, 'utc':'second'}]
        ready = threading.Event()
        def sample(_self):
            row = rows.pop(0) if len(rows)>1 else rows[0]
            if row['utc']=='second':ready.set()
            return row
        with tempfile.TemporaryDirectory() as directory, patch.object(module.MemorySamples, 'sample', sample):
            samples = module.MemorySamples(SimpleNamespace(output=Path(directory)))
            try:self.assertTrue(ready.wait(5), 'owned sampler never recorded the second value')
            finally:samples.close()
            result = samples.summary()
            self.assertEqual(result['anonymousPeakBytes'],200)
            self.assertEqual(result['filePeakBytes'],900)
            self.assertEqual(result['atAnonymousPeak']['file'],50)
            self.assertEqual(result['maxMergeThreads'],4)


class FixedSeedShapeTests(unittest.TestCase):
    def test_shape_uses_only_published_component_versions(self):
        import json
        import subprocess
        import tempfile
        function = next(node for node in ast.parse(GATE.read_text()).body
                        if isinstance(node,ast.FunctionDef) and node.name=='disk_shape')
        with tempfile.TemporaryDirectory() as directory:
            folder=Path(directory);index=folder/'docs';index.mkdir();segment='a'*32
            ActiveSegmentByteTests().fixture(index,segment,10)
            (index/(segment+'.999.del')).write_bytes(b'x'*64)
            (index/'committed_seq').write_text('32')
            scope={'A':SimpleNamespace(native_smoke=True),'H':GATE.parent,'json':json,'subprocess':subprocess}
            exec(compile(ast.Module(body=[function],type_ignores=[]),str(GATE),'exec'),timing_scope(self,scope))
            shape=scope['disk_shape'](SimpleNamespace(folder=folder))
            self.assertEqual(shape['selectedBytes'],60)
            self.assertEqual(shape['segments'],1)


class ProductFixtureGuardTests(unittest.TestCase):
    def test_profiles_generate_exact_legal_records(self):
        import json
        import subprocess
        module = (GATE.parent / 'product_fixture.mjs').as_uri()
        code = '''import {document, fixtures, profile} from %s;
const rows=[];for(const name of ['T','L'])for(const i of [0,14975,1600000])for(const vectors of [false,true]){
const value=document(i,name,vectors);rows.push({name,bytes:Buffer.byteLength(JSON.stringify(value)),expected:profile(name).recordBytes,
limit:fixtures.recordLimitBytes,batch:profile(name).seedBatchSize,fields:Object.keys(value),textLengths:['title','description','details'].map(k=>value[k].length)});}
console.log(JSON.stringify(rows));''' % json.dumps(module)
        rows = json.loads(subprocess.check_output(['node', '--input-type=module', '-e', code], text=True))
        self.assertEqual(len(rows), 12)
        for row in rows:
            self.assertEqual(row['bytes'], row['expected'])
            self.assertLessEqual(row['bytes'], row['limit'])
            self.assertEqual(row['batch'] % 32, 0)
            self.assertLessEqual(row['batch'], 1000)
            self.assertTrue({'title','description','details','brand','department'} <= set(row['fields']))
            self.assertNotIn('payload', row['fields'])
            self.assertTrue(all(0 < size < row['bytes'] / 2 for size in row['textLengths']))

    def test_manifest_rejects_nonproduction_settings_and_controls(self):
        fixture = FixedSeedTransportTests().module('seed_fixture')
        for field, value in [('recordJsonBytes', {'min':65536,'max':65536}),
                             ('fixture','unknown'), ('settings',{}),
                             ('productionDefaults',{'recordLimitOverride':True,'mergeOverride':False}),
                             ('productionDefaults',{'recordLimitOverride':False,'mergeOverride':True})]:
            metadata = FixedSeedTransportTests().metadata();metadata[field] = value
            with self.subTest(field=field,value=value), self.assertRaises(ValueError):
                fixture.require_product_metadata(metadata)

    def test_profile_mismatch_is_rejected_before_any_put(self):
        import tempfile
        from unittest.mock import patch
        transport = FixedSeedTransportTests();fixture = transport.module('seed_fixture')
        with transport.store() as (store, objects), tempfile.TemporaryDirectory() as directory:
            with patch.object(fixture, 'snapshot_shape', return_value=transport.metadata()['diskShape']):
                path=Path(directory)/'T';fixture.retain_seed(path,store,transport.metadata())
            objects.clear()
            with self.assertRaisesRegex(ValueError,'profile differs'):
                fixture.restore_seed(path,store,'replace','L')
            self.assertEqual(objects,{})

    def test_effective_container_controls_must_be_unset(self):
        import os
        import subprocess
        function = next(n for n in ast.parse(GATE.read_text()).body
                        if isinstance(n,ast.FunctionDef) and n.name=='production_defaults')
        for flag in [None,'FLAPJACK_MAX_RECORD_BYTES','FLAPJACK_WRITE_QUEUE_MIN_MERGE_SEGMENTS',
                     'FLAPJACK_WRITE_QUEUE_MAX_DOCS_BEFORE_MERGE','FLAPJACK_MEMORY_LIMIT_MB']:
            environment={'PATH':os.defpath}
            if flag:environment[flag]='controlled-test-value'
            # Execute the actual effective-environment shell check, without Docker
            # or inheriting any ambient credentials into this controlled process.
            def execute(command,**options):
                return subprocess.run(command[-3:],env=environment,**options)
            scope={'A':SimpleNamespace(native_smoke=False),
                   'subprocess':SimpleNamespace(run=execute,DEVNULL=subprocess.DEVNULL)}
            exec(compile(ast.Module(body=[function],type_ignores=[]),str(GATE),'exec'),timing_scope(self,scope))
            with self.subTest(flag=flag):
                if flag:
                    with self.assertRaisesRegex(ValueError,'container overrides'):
                        scope['production_defaults'](SimpleNamespace(env={},name='owned'))
                else:
                    self.assertEqual(scope['production_defaults'](SimpleNamespace(env={},name='owned')),
                                     {'recordLimitOverride':False,'mergeOverride':False})

    def test_readback_window_separates_idle_and_working_mergers(self):
        module = FixedSeedTransportTests().module('memory_samples')
        def row(anon,ticks,state='S'):
            return {'anon':anon,'file':900,'mergeThreads':[{'name':'merge_thread_0','ticks':ticks,'state':state}]}
        measured=module.summarize_window([row(100,10),row(300,10),row(200,10)])
        self.assertEqual(measured['anonymousPeakBytes'],300)
        self.assertFalse(measured['mergesObserved'])
        self.assertEqual(measured['mergeCpuTicks'],0)
        self.assertTrue(module.summarize_window([row(100,10),row(300,11)])['mergesObserved'])
        self.assertTrue(module.summarize_window([row(100,10),row(300,10,'R')])['mergesObserved'])
        with self.assertRaisesRegex(ValueError,'no memory samples'):
            module.summarize_window([])

    def test_record_verification_cannot_succeed_with_incomplete_counts(self):
        function = next(n for n in ast.parse(GATE.read_text()).body
                        if isinstance(n,ast.FunctionDef) and n.name=='verify')
        for checked,count in [(1,2),(2,3)]:
            scope={'sdk':lambda *_a,**_k:None,
                   'finish':lambda *_a,**_k:{'wrong':[],'checked':checked,'recordCount':count}}
            exec(compile(ast.Module(body=[function],type_ignores=[]),str(GATE),'exec'),timing_scope(self,scope))
            with self.subTest(checked=checked,count=count), self.assertRaisesRegex(AssertionError,'verification count'):
                scope['verify'](SimpleNamespace(folder=Path('controlled')),'controlled',[0,1])

    def readback_scope(self, directory, samples, middle, verify):
        import datetime
        import json
        function=next(n for n in ast.parse(GATE.read_text()).body
                      if isinstance(n,ast.FunctionDef) and n.name=='readback')
        (directory/'memory-samples.jsonl').write_text(json.dumps(middle)+'\n')
        class Sampler:
            def sample(self):
                value=samples.pop(0)
                if isinstance(value,Exception):raise value
                return value
        engine=SimpleNamespace(memory_samples=Sampler(),output=directory,folder=Path('fresh-follower'))
        scope={'A':SimpleNamespace(native_smoke=False),'Path':Path,'json':json,'datetime':datetime,
               'result':{'failures':[]},'verify':verify,'save':lambda:None,
               'disk_shape':lambda _e:{'docstoreBlockBytes':16384},
               'summarize_window':FixedSeedTransportTests().module('memory_samples').summarize_window}
        exec(compile(ast.Module(body=[function],type_ignores=[]),str(GATE),'exec'),timing_scope(self,scope))
        return engine,scope

    def test_readback_records_quiet_memory_and_refuses_a_merge_contaminated_window(self):
        import tempfile
        before={'utc':'2026-12-04T01:00:00+00:00','anon':100,'file':900,'mergeThreads':[]}
        after={**before,'utc':'2026-12-04T01:00:01+00:00'}
        for working in [False,True]:
            middle={**before,'utc':'2026-12-04T01:00:00.500000+00:00','anon':300,
                    'mergeThreads':[{'name':'merge_thread_0','ticks':1,'state':'R'}] if working else []}
            with tempfile.TemporaryDirectory() as path:
                engine,scope=self.readback_scope(Path(path),[before,after],middle,lambda *_a:{'checked':2})
                self.assertEqual(scope['readback'](engine,[0,1]),{'checked':2})
                self.assertEqual(scope['result']['readBack']['anonymousPeakBytes'],300)
                self.assertEqual(scope['result']['readBack']['mergesObserved'],working)
                self.assertEqual(bool(scope['result']['failures']),working)

    def test_readback_sampling_failure_does_not_mask_original_verification_failure(self):
        import tempfile
        before={'utc':'2026-12-04T01:00:00+00:00','anon':100,'file':900,'mergeThreads':[]}
        def refused(*_a):raise RuntimeError('original verification failure')
        with tempfile.TemporaryDirectory() as path:
            engine,scope=self.readback_scope(Path(path),[before,OSError('controlled sample failure')],before,refused)
            with self.assertRaisesRegex(RuntimeError,'original verification failure'):
                scope['readback'](engine,[0,1])
            self.assertEqual(scope['result']['readBack']['measurementError'],'OSError')
            self.assertIn('read-back memory measurement missing',scope['result']['failures'])


class RestoreMemoryAndCleanupTests(unittest.TestCase):
    def module(self, name):
        import sys
        from unittest.mock import patch
        with patch.object(sys, 'path', [str(ROOT/'engine/tests/ha_slice1'),str(ROOT/'engine/tests/large_ha_nightly'),*sys.path]):
            return FixedSeedTransportTests().module(name)

    def test_memory_is_recorded_before_restored_metadata_exists(self):
        from unittest.mock import patch
        module = self.module('memory_samples')
        sampler = module.MemorySamples.__new__(module.MemorySamples)
        sampler.engine = SimpleNamespace(pidfile=Path('owned.pid'),folder=Path('restoring'),name='owned',volume_name='owned-volume')
        with patch.object(module.subprocess,'check_output',return_value='anon 1000\nfile 2000\nkernel 100\nTHREADS\nMETA\n'):
            row = sampler.sample()
        self.assertEqual(row['anon'],1000)
        self.assertEqual(row['file'],2000)
        self.assertIsNone(row['segments'])

    def test_capture_validation_error_still_removes_owned_resources(self):
        import tempfile
        from unittest.mock import patch
        module = self.module('capped_engine')
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);out=root/'output';out.mkdir();log=root/'engine.log'
            engine=module.ContainerEngine.__new__(module.ContainerEngine)
            engine.closed=False;engine.memory_samples=SimpleNamespace(close=lambda:None)
            def invalid(_label):raise RuntimeError('controlled cap mismatch')
            engine.capture_memory=invalid;engine.process=SimpleNamespace(poll=lambda:0)
            engine.name='owned-engine';engine.volume_name='owned-volume';engine.output=out
            engine.phase='restore';engine.log=log.open('wb');engine.log.write(b'owned log')
            engine.base='http://owned.invalid';engine._auth_headers={}
            calls=[]
            with patch.object(module.subprocess,'run',side_effect=lambda command,**_kw:calls.append(command) or SimpleNamespace(returncode=0)),patch.object(module,'release_engine_auth'):
                with self.assertRaisesRegex(RuntimeError,'controlled cap mismatch'):engine.close()
            self.assertIn(['docker','rm','-fv','owned-engine'],calls)
            self.assertIn(['docker','volume','rm','owned-volume'],calls)
            self.assertTrue(engine.closed)
            self.assertEqual((out/'restore-engine.log').read_bytes(),b'owned log')


class RegistrationRateTests(unittest.TestCase):
    def test_rates_compare_the_same_registration_window(self):
        import datetime
        import json
        import tempfile
        function = next(node for node in ast.parse(GATE.read_text()).body
                        if isinstance(node,ast.FunctionDef) and node.name=='record_registration_rates')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root/'engine.log'
            def utc(second):return f'2026-12-04T00:00:{second:02d}+00:00'
            log.write_text('banner\n' + '\n'.join(json.dumps({'timestamp':utc(second),
                'fields':{'message':f'[WQ docs] commit_batch: {count} operations'}})
                for second,count in [(0,7),(3,1),(12,4)]))
            sdk = root/'sdk.json';sdk.write_text(json.dumps({'acks':[{'completedUtc':utc(second),'count':32} for second in [0,2,4,10,12]]}))
            registration = {'label':'follower','seconds':10,'startedUtc':utc(1),'endedUtc':utc(11),
                'progress':[{'utc':utc(1),'elapsedSeconds':0,'followerSourceSeq':320,'writerSourceSeq':640},
                            {'utc':utc(11),'elapsedSeconds':10,'followerSourceSeq':448,'writerSourceSeq':736}]}
            scope = {'Path':Path,'datetime':datetime,'json':json,'result':{'registrations':[registration]},
                     'engines':[SimpleNamespace(folder=Path('follower'),log=SimpleNamespace(name=log))],
                     'processes':[(None,None,{'mode':'overwrite','result':str(sdk)})]}
            exec(compile(ast.Module(body=[function],type_ignores=[]),str(GATE),'exec'),timing_scope(self,scope))
            scope['record_registration_rates']()
            self.assertEqual(registration['followerSourceOperations'],128)
            self.assertEqual(registration['followerBatchesPerSecond'],.4)
            self.assertEqual(registration['followerSourceOperationsPerSecond'],12.8)
            self.assertEqual(registration['writerSourceOperationsPerSecond'],9.6)
            self.assertEqual(registration['writerBatchesAcknowledged'],3)
            self.assertEqual(registration['writerBatchesPerSecond'],.3)
            self.assertEqual(registration['writerAcknowledgedOperationsPerSecond'],9.6)


class NightlyVerdictTests(unittest.TestCase):
    def finish(self, result, *, cleanup_error=False, network_failure=False):
        tree = ast.parse(GATE.read_text(), filename=str(GATE))
        index, gate = next(
            (i, node) for i, node in reversed(list(enumerate(tree.body)))
            if isinstance(node, ast.Try)
        )
        # This is the actual end-of-process path, with only external resource
        # adapters replaced. A recorded red gate used to exit successfully.
        code = compile(ast.Module(body=gate.finalbody + tree.body[index + 1:],
                                  type_ignores=[]), str(GATE), "exec")
        saved = []

        def close(_engine):
            if cleanup_error:
                raise RuntimeError("controlled owned-engine cleanup failure")

        scope = {
            "safety": False, "result": result, "processes": [],
            "engines": [object()] if cleanup_error else [], "close": close,
            "subprocess": SimpleNamespace(run=lambda *_a, **_k: SimpleNamespace(returncode=int(network_failure)), DEVNULL=-3),
            "shutil": SimpleNamespace(rmtree=lambda _path: None),
            "network": "owned-nightly-test", "work": Path("owned-nightly-test"),
            "save": lambda: saved.append(dict(result)),
            "sys": __import__("sys"),
        }
        try:
            exec(code, timing_scope(self, scope))
        except SystemExit as error:
            return error.code, result, saved
        return 0, result, saved

    def test_successful_gate_exits_green(self):
        code, _, saved = self.finish({"pass": True, "failures": []})
        self.assertEqual(code, 0)
        self.assertTrue(saved)

    def test_seed_timing_is_judged_only_when_this_run_ingested_the_seed(self):
        tree=ast.parse(GATE.read_text(),filename=str(GATE))
        check=next(node for node in ast.walk(tree)if isinstance(node,ast.If)
                   and any(isinstance(child,ast.Constant)and child.value=='seed failure or timeout'
                           for child in ast.walk(node))and not any(isinstance(child,ast.Try)for child in ast.walk(node)))
        # Execute the narrow actual seed verdict, retaining the same failed-call and timeout bars.
        for restored in (False,True):
            for failed,timeouts in [(0,0),(1,0),(0,7)]:
                result={'seed':{'failedCalls':failed,'timeoutFrames':timeouts},'failures':[]}
                scope={'A':SimpleNamespace(seed_fixture=Path('retained')if restored else None),'result':result}
                exec(compile(ast.Module(body=[check],type_ignores=[]),str(GATE),'exec'),timing_scope(self,scope))
                self.assertEqual(result['failures'],['seed failure or timeout']if failed or (not restored and timeouts)else[])

    def test_recorded_write_failure_exits_red(self):
        code, result, _ = self.finish({
            "pass": False, "failures": ["failed write or timeout with workers=8"]})
        self.assertNotEqual(code, 0, "a failed gate must fail the hosted step")
        self.assertFalse(result["pass"])

    def test_recorded_hold_failure_exits_red(self):
        code, _, _ = self.finish({
            "pass": False, "failures": ["snapshot hold exceeded2000ms"]})
        self.assertNotEqual(code, 0)

    def test_truthy_nonboolean_verdict_is_not_accepted(self):
        code, _, _ = self.finish({"pass": "false", "failures": []})
        self.assertNotEqual(code, 0)

    def test_owned_cleanup_failure_exits_red(self):
        code, result, _ = self.finish({"pass": True, "failures": []}, cleanup_error=True)
        self.assertNotEqual(code, 0)
        self.assertEqual(result["cleanupErrors"], ["controlled owned-engine cleanup failure"])

    def test_network_cleanup_failure_exits_red(self):
        code, result, _ = self.finish({"pass": True, "failures": []}, network_failure=True)
        self.assertNotEqual(code, 0)
        self.assertIn("owned fixture network cleanup failed", result["cleanupErrors"])

    def test_missing_anonymous_samples_cannot_qualify(self):
        code, result, _ = self.finish({
            "pass": True, "failures": [],
            "engineMemory": [{"label":"follower", "kernel": {
                "peak_memory_bytes": 1000, "memory_events": {"oom_kill":0},
                "sampled":{"samples":0}}}]})
        self.assertNotEqual(code, 0)
        self.assertIn("anonymous memory sampling missing", result["failures"])

    def test_kernel_oom_evidence_exits_red(self):
        code, result, _ = self.finish({
            "pass": True, "failures": [],
            "engineMemory": [{"label":"follower", "kernel": {"peak_memory_bytes": 1500 * 1024**2,
                                           "sampled":{"samples":1},
                                           "memory_events": {"oom_kill": 1}}}]})
        self.assertNotEqual(code, 0)
        self.assertFalse(result["pass"])
        self.assertEqual(result["oomKills"], 1)


class PrivateNightlyGuardTests(unittest.TestCase):
    def test_mirrored_jobs_only_run_on_private_main(self):
        import re
        text = (ROOT / ".github/workflows/large-ha-nightly.yml").read_text()
        jobs = text.split("\njobs:\n", 1)[1]
        blocks = re.findall(r"^  ([\w-]+):\n(.*?)(?=^  [\w-]+:\n|\Z)", jobs,
                            re.MULTILINE | re.DOTALL)
        self.assertTrue(blocks)
        for name, block in blocks:
            guard = re.search(r"^    if: (.+)$", block, re.MULTILINE)
            self.assertIsNotNone(guard, name)
            source = guard.group(1).removeprefix("${{").removesuffix("}}").strip()
            expression = ast.parse(re.sub(r"!(?!=)", "not ", source).replace("&&", " and ").replace("||", " or ").strip(), mode="eval")
            for repository, ref, allowed in [
                ("gridl-dev/flapjack_dev", "refs/heads/main", True),
                ("flapjackhq/flapjack", "refs/heads/main", False),
                ("gridl-dev/flapjack_dev", "refs/heads/feature", False),
                ("gridl-dev/flapjack_dev", "refs/pull/1/merge", False),
            ]:
                github = {"repository": repository, "ref": ref, "event_name": "workflow_dispatch"}
                inputs = {"scenario": "all", "operation": "gate"}

                def value(node):
                    if isinstance(node, ast.Constant):
                        return node.value
                    if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id in {'always','cancelled'} and not node.args:
                        return node.func.id == 'always'
                    if isinstance(node, ast.UnaryOp) and isinstance(node.op, ast.Not):
                        return not value(node.operand)
                    if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and node.value.id in {"github", "inputs"}:
                        return {"github": github, "inputs": inputs}[node.value.id][node.attr]
                    if isinstance(node, ast.BoolOp):
                        operands = [value(item) for item in node.values]
                        if isinstance(node.op, ast.And):
                            return all(operands)
                        if isinstance(node.op, ast.Or):
                            return any(operands)
                    if isinstance(node, ast.Compare) and len(node.ops) == 1 and isinstance(node.ops[0], ast.Eq):
                        return value(node.left) == value(node.comparators[0])
                    if isinstance(node, ast.Compare) and len(node.ops) == 1 and isinstance(node.ops[0], ast.NotEq):
                        return value(node.left) != value(node.comparators[0])
                    raise AssertionError("unsupported private workflow guard")

                with self.subTest(job=name, repository=repository, ref=ref):
                    self.assertIs(value(expression.body), allowed)
                    if repository == "gridl-dev/flapjack_dev" and ref == "refs/heads/main":
                        inputs["scenario"] = "natural"
                        self.assertIs(value(expression.body), name in {"build", "natural"}, "natural-only dispatch must not start HA fixtures or gating jobs")



class RestoredEngineControlTests(unittest.TestCase):
    def test_restored_engines_use_selected_build_on_the_same_archive(self):
        import tempfile
        tree = ast.parse(GATE.read_text(), filename=str(GATE))
        start = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "start")
        for native,prepare in [(False,False),(True,False),(False,True),(True,True)]:
            with self.subTest(native=native,prepare=prepare), tempfile.TemporaryDirectory() as directory:
                root = Path(directory).resolve()
                calls = []

                class FakeEngine:
                    def __init__(self, binary, _folder, _configuration, **_options):
                        self.base = "http://owned.invalid"
                        calls.append((binary, getattr(type(self), "target_volume", None), dict(_configuration)))

                primary = root / "new/release/flapjack"
                restored = root / "old/release/flapjack"
                output = root / "output"
                output.mkdir()
                scope = {
                    "A": SimpleNamespace(output=output, binary=primary, restored_binary=None if prepare else restored,
                                         native_smoke=native, scenario="replace", follower_control_seconds=0 if prepare else 900, prepare_seed=Path('fixture') if prepare else None, seed_fixture=None, memory_mib=3400),
                    "Engine": FakeEngine, "ContainerEngine": FakeEngine, "work": root / "data",
                    "production_defaults": lambda _e: {'recordLimitOverride':False,'mergeOverride':False},
                    "env": {}, "engines": [], "network": "owned-control",
                    "time": __import__("time"), "datetime":__import__("datetime"), "result": {}, "save": lambda: None,
                    "request": lambda *_a, **_k: (202, b"{}", {}),
                    "state": lambda _e: {"state": "following", "end_confirmed_at_ms": 1},
                    "until": lambda predicate, *_a: self.assertTrue(predicate()),
                    "identity": {}, "bucket": "owned", "prefix": "owned/",
                    "store": SimpleNamespace(region="owned"),
                }
                exec(compile(ast.Module(body=[start], type_ignores=[]), str(GATE), "exec"), timing_scope(self, scope))
                scope["start"]("primary")
                scope["start"]("first-follower")
                scope["start"]("normal-follower-2")
                selected=primary if prepare else restored
                self.assertEqual([call[0] for call in calls], [primary, selected, selected])
                if not native:
                    self.assertEqual([call[1] for call in calls], [str(primary.parents[1]), str(selected.parents[1]), str(selected.parents[1])])
                for call in calls:
                    for key in ('FLAPJACK_MAX_RECORD_BYTES','FLAPJACK_WRITE_QUEUE_MIN_MERGE_SEGMENTS','FLAPJACK_WRITE_QUEUE_MAX_DOCS_BEFORE_MERGE'):
                        self.assertNotIn(key,call[2])

    def test_selected_pipeline_reaches_every_capped_writer_and_follower(self):
        import os,tempfile
        from unittest.mock import patch
        tree=ast.parse(GATE.read_text(),filename=str(GATE))
        environment=next(node for node in ast.walk(tree)if isinstance(node,ast.Assign)
                         and any(isinstance(t,ast.Name)and t.id=='env'for t in node.targets))
        start=next(node for node in tree.body if isinstance(node,ast.FunctionDef)and node.name=='start')
        recorded=next(node for node in ast.walk(tree)if isinstance(node,ast.Assign)
                      and any(isinstance(t,ast.Subscript)and isinstance(t.value,ast.Name)
                              and t.value.id=='result'and isinstance(t.slice,ast.Constant)
                              and t.slice.value=='pipelineEnabled'for t in node.targets))
        labels=['primary','first-follower',*[f'normal-follower-{n}'for n in range(2,7)],
                'measured-follower-1','measured-follower-8','final-follower']
        for scenario in ('replace','vectors'):
            for selected in ('0','1'):
                with self.subTest(scenario=scenario,pipeline=selected),tempfile.TemporaryDirectory()as directory:
                    root=Path(directory);output=root/'output';output.mkdir();calls=[]
                    class FakeEngine:
                        def __init__(self,_binary,folder,configuration,**_options):
                            self.base='http://owned.invalid'
                            calls.append((folder.name,dict(configuration)))
                    scope={'os':os,'store':SimpleNamespace(env=lambda:{},region='owned'),
                           'bucket':'owned','prefix':'owned/','identity':{},
                           'A':SimpleNamespace(output=output,binary=root/'release/flapjack',restored_binary=None,
                               native_smoke=False,scenario=scenario,seed_fixture=Path('fixed-seed'),
                               memory_mib=3400,follower_control_seconds=0,prepare_seed=None),
                           'Engine':FakeEngine,'ContainerEngine':FakeEngine,'work':root/'data',
                           'production_defaults':lambda _e:{'recordLimitOverride':False,'mergeOverride':False},
                           'engines':[],'network':'owned','time':__import__('time'),'datetime':__import__('datetime'),
                           'result':{},'save':lambda:None,'request':lambda *_a,**_k:(202,b'{}',{}),
                           'state':lambda _e:{'state':'following','end_confirmed_at_ms':1},
                           'until':lambda predicate,*_a:self.assertTrue(predicate())}
                    with patch.dict(os.environ,{'FLAPJACK_HA_PIPELINE':selected}):
                        exec(compile(ast.Module(body=[environment,recorded,start],type_ignores=[]),str(GATE),'exec'),timing_scope(self,scope))
                    for label in labels:scope['start'](label)
                    self.assertIs(scope['result']['pipelineEnabled'],selected=='1')
                    self.assertEqual([label for label,_ in calls],labels)
                    self.assertEqual([cfg.get('FLAPJACK_HA_PIPELINE')for _,cfg in calls],[selected]*len(labels))
                    self.assertEqual(FakeEngine.memory_limit,'3400m')
                    self.assertEqual(FakeEngine.cpu_limit,2)

    def test_vector_seed_restart_rechecks_and_retains_production_defaults(self):
        import tempfile
        tree = ast.parse(GATE.read_text(), filename=str(GATE))
        start = next(n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == 'start')
        for native in (False, True):
            with self.subTest(native=native), tempfile.TemporaryDirectory() as directory:
                root=Path(directory).resolve();output=root/'output';output.mkdir()
                children=[];checked=[]
                class FakeEngine:
                    image='owned-image'
                    def __init__(self,*_args,**_kwargs):
                        children.append(self);self.ordinal=len(children)
                        self.base='http://owned.invalid';self.volume_name='owned-vector-volume'
                def defaults(child):
                    checked.append(child.ordinal)
                    return {'recordLimitOverride':False,'mergeOverride':False,'instance':child.ordinal}
                scope={
                    'A':SimpleNamespace(output=output,binary=root/'release/flapjack',restored_binary=None,
                        native_smoke=native,scenario='vectors',seed_fixture=None,memory_mib=3400,follower_control_seconds=0,prepare_seed=Path('fixture')),
                    'Engine':FakeEngine,'ContainerEngine':FakeEngine,'work':root/'data',
                    'production_defaults':defaults,'env':{},'engines':[],'network':'owned',
                    'time':__import__('time'),'datetime':__import__('datetime'),'result':{},'save':lambda:None,
                    'request':lambda *_a,**_k:(202,b'{}',{}),
                    'state':lambda _e:{'state':'following','end_confirmed_at_ms':1},
                    'until':lambda predicate,*_a:self.assertTrue(predicate()),
                    'identity':{},'bucket':'owned','prefix':'owned/',
                    'store':SimpleNamespace(region='owned'),'promote':lambda *_a:None,'close':lambda *_a:None,
                    'subprocess':SimpleNamespace(run=lambda *_a,**_k:None),
                }
                exec(compile(ast.Module(body=[start],type_ignores=[]),str(GATE),'exec'),timing_scope(self,scope))
                child=scope['start']('primary')
                self.assertEqual(len(children),2,'must exercise the configured vector restart')
                self.assertEqual(child.production_defaults,{'recordLimitOverride':False,'mergeOverride':False,'instance':2})
                self.assertEqual(checked,[1,2],'check each actual child, not copied pre-restart metadata')

    def test_mixed_source_cannot_be_used_for_qualification(self):
        import subprocess
        import sys
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "must-not-create"
            call = subprocess.run([sys.executable, str(GATE), "missing-primary", "--output", str(output),
                                   "--scenario", "replace", "--seed-fixture", "missing-seed", "--restored-binary", "missing-old"],
                                  capture_output=True, text=True)
            self.assertNotEqual(call.returncode, 0)
            self.assertIn("requires the non-qualifying", call.stderr)
            self.assertFalse(output.exists())

    def test_artifact_identity_records_each_actual_binary(self):
        import hashlib
        import json
        import tempfile
        tree = ast.parse(GATE.read_text(), filename=str(GATE))
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "artifact_identity")
        calls = []
        def probe(command, **_options):
            calls.append(command)
            return json.dumps({"profile": "release", "revision": str(command[6])})
        scope = {"A": SimpleNamespace(native_smoke=False), "json": json, "hashlib": hashlib,
                 "ContainerEngine": SimpleNamespace(image="owned-runtime"),
                 "subprocess": SimpleNamespace(check_output=probe)}
        exec(compile(ast.Module(body=[function], type_ignores=[]), str(GATE), "exec"), timing_scope(self, scope))
        with tempfile.TemporaryDirectory() as directory:
            for name, contents in [("new", b"new-build"), ("old", b"old-build")]:
                binary = Path(directory).resolve() / name / "release/flapjack"
                binary.parent.mkdir(parents=True)
                binary.write_bytes(contents)
                result = scope["artifact_identity"](binary)
                self.assertEqual(result["artifactSha256"], hashlib.sha256(contents).hexdigest())
                self.assertIn(str(binary.parents[1]) + ":/ha-target:ro", calls[-1])

    def test_docker_refuses_a_path_other_than_the_executable_it_launches(self):
        import hashlib
        import json
        import tempfile
        tree = ast.parse(GATE.read_text(), filename=str(GATE))
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == "artifact_identity")
        calls = []
        scope = {"A": SimpleNamespace(native_smoke=False), "json": json, "hashlib": hashlib,
                 "ContainerEngine": SimpleNamespace(image="owned-runtime"),
                 "subprocess": SimpleNamespace(check_output=lambda *_a, **_k: calls.append(True) or '{"profile":"release"}')}
        exec(compile(ast.Module(body=[function], type_ignores=[]), str(GATE), "exec"), timing_scope(self, scope))
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory).resolve() / "release/flapjack-pre236"
            binary.parent.mkdir()
            binary.write_bytes(b"selected-but-not-executed")
            (binary.parent / "flapjack").write_bytes(b"wrong-neighbor")
            with self.assertRaisesRegex(ValueError, "release/flapjack"):
                scope["artifact_identity"](binary)
            self.assertEqual(calls, [], "reject before starting the wrong neighboring binary")


class ActiveSegmentByteTests(unittest.TestCase):
    extensions = ("idx", "pos", "fast", "fieldnorm", "term", "store")

    def fixture(self, root, segment, size, *, deletes=None, opstamp=1):
        import json
        for extension in self.extensions:
            (root / f"{segment}.{extension}").write_bytes(b"x" * size)
        if deletes:
            (root / f"{segment}.{deletes['opstamp']}.del").write_bytes(b"deleted")
        (root / "meta.json").write_text(json.dumps({"segments":[{
            "segment_id":segment,"max_doc":3,"deletes":deletes}],"opstamp":opstamp}))

    def observe(self, root):
        import contextlib
        import io
        import json
        import re
        import runpy
        import sys
        from unittest.mock import patch
        helper = ROOT / "engine/tests/large_ha_nightly/active_bytes.py"
        out = io.StringIO()
        with patch.object(sys,"argv",["active_bytes",str(root)]), contextlib.redirect_stdout(out):
            if helper.exists():
                runpy.run_path(str(helper),run_name="__main__")
            else:
                source=(ROOT / "engine/tests/large_ha_nightly/gate_client.mjs").read_text()
                match=re.search(r"'python3','-c',(\"(?:[^\"\\]|\\.)*\")",source)
                self.assertIsNotNone(match,"exercise the current embedded observer")
                exec(json.loads(match.group(1)),{})
        return int(out.getvalue().strip())

    def test_live_byte_observation_restarts_only_after_metadata_changes(self):
        import tempfile
        from unittest.mock import patch
        old="a"*32;new="b"*32
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);self.fixture(root,old,11)
            original=Path.stat;swapped=False
            def stat(path,*args,**kwargs):
                nonlocal swapped
                result=original(path,*args,**kwargs)
                if path.name==old+".term" and not swapped:
                    swapped=True
                    self.fixture(root,new,23,deletes={"opstamp":42,"num_deleted_docs":1},opstamp=2)
                    for extension in self.extensions:(root/f"{old}.{extension}").unlink()
                return result
            with patch.object(Path,"stat",stat):
                self.assertEqual(self.observe(root),6*23+len(b"deleted"))
            self.assertTrue(swapped)

    def test_stable_missing_referenced_file_is_an_error(self):
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);segment="a"*32;self.fixture(root,segment,11)
            missing=root/f"{segment}.term";missing.unlink()
            with self.assertRaises(FileNotFoundError) as error:self.observe(root)
            self.assertEqual(Path(error.exception.filename),missing)

    def test_unreferenced_and_temporary_files_do_not_inflate_active_bytes(self):
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);segment="a"*32;self.fixture(root,segment,11)
            (root/f"{segment}.temporary").write_bytes(b"x"*1000)
            (root/("b"*32+".idx")).write_bytes(b"x"*1000)
            self.assertEqual(self.observe(root),6*11)

    def test_missing_published_delete_component_is_an_error(self):
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);segment="a"*32
            self.fixture(root,segment,11,deletes={"opstamp":42,"num_deleted_docs":1})
            missing=root/f"{segment}.42.del";missing.unlink()
            with self.assertRaises(FileNotFoundError) as error:self.observe(root)
            self.assertEqual(Path(error.exception.filename),missing)

    def test_continuously_changing_metadata_never_returns_a_mixed_size(self):
        import json
        import tempfile
        from unittest.mock import patch
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);self.fixture(root,"a"*32,11)
            original=Path.read_bytes;reads=0
            def read(path):
                nonlocal reads
                data=original(path)
                if path.name=="meta.json":
                    reads+=1;meta=json.loads(data);meta["opstamp"]=reads;data=json.dumps(meta).encode()
                return data
            with patch.object(Path,"read_bytes",read),self.assertRaisesRegex(RuntimeError,"kept changing"):
                self.observe(root)
            self.assertEqual(reads,64,"exactly32bounded attempts, with no guessed byte count")


if __name__ == "__main__":
    unittest.main()
