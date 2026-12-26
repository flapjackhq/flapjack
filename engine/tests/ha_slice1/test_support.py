"""Offline harness checks. All SDK responses are stubbed; network is forbidden."""
import io
import json
import os
import subprocess
from pathlib import Path
from types import SimpleNamespace
import tempfile
import time
import unittest
from unittest.mock import Mock, patch
from datetime import datetime, timezone
from xml.etree import ElementTree as ET

from large import document
from memory import PeakMemory
from run import binary_info, parse_args
from stores import CredentialFile, S3Store, safe_prefix


class HarnessTests(unittest.TestCase):
    def test_first_hop_includes_single_node_and_both_existing_pair_cases(self):
        import first_hop
        with tempfile.TemporaryDirectory() as root, patch.object(first_hop,'run_single_node',create=True,return_value={'passed':True}) as single, patch.object(first_hop,'run_case',return_value={'passed':True}) as pair, patch.object(first_hop,'run_new_follower',return_value={'passed':True}) as follower:
            result=first_hop.run_first_hop('old','new',None,Path(root),None)
            single.assert_called_once_with('old','new',Path(root),None)
            self.assertEqual([c.args[-1] for c in pair.call_args_list],[False,True])
            self.assertEqual([c.args[-1] for c in follower.call_args_list],[False,True])
            self.assertEqual(set(result['cases']), {'single_node', 'acknowledged_prefix', 'unconfirmed_suffix',
                                                   'new-follower-planned', 'new-follower-crash'})
            self.assertTrue(result['passed'])

    def test_single_node_same_directory_preserves_data_and_accepts_new_writes(self):
        import copy
        import first_hop
        for lose_old_data in (False,True):
            with self.subTest(lose_old_data=lose_old_data), tempfile.TemporaryDirectory() as root:
                state={'documents':{},'settings':{},'rules':[],'synonyms':[]};events=[];paths=[];closed=[]
                def start(binary,path,environment):
                    self.assertEqual(environment['FLAPJACK_HA_S3_LOG'],'0')
                    if binary=='new':
                        self.assertEqual(events[-1],('stop','old'))
                        if lose_old_data:state['documents'].clear()
                    paths.append(path);events.append(('start',binary))
                    return SimpleNamespace(base=binary,close=lambda:closed.append(binary))
                def write(engine,suffix,method='POST',body=None):
                    if suffix=='batch':
                        for r in body['requests']:state['documents'][r['body']['objectID']]=r['body']
                    else:state[suffix]=body
                    events.append(('write',engine.base))
                def stop(engine):events.append(('stop',engine.base))
                with patch.object(first_hop,'Engine',side_effect=start),patch.object(first_hop,'write',side_effect=write),patch.object(first_hop,'view',create=True,side_effect=lambda e:copy.deepcopy(state)),patch('handoff.view',side_effect=lambda e:copy.deepcopy(state)),patch.object(first_hop,'stop_gracefully',side_effect=stop),patch.object(first_hop,'api',return_value={'version':'1.0.36','revision':'fab7c36d041e137114d58535d8a7695b05ae8773','profile':'release'}):
                    if lose_old_data:
                        with self.assertRaises(AssertionError):first_hop.run_single_node('old','new',Path(root),None)
                    else:
                        result=first_hop.run_single_node('old','new',Path(root),None)
                        self.assertTrue(result['passed']);self.assertEqual(result['phase'],'complete')
                        self.assertIn(('write','new'),events);self.assertEqual(events[-1],('stop','new'))
                        self.assertEqual(paths[0],paths[1])
                    self.assertEqual(sorted(closed),['new','old'])

    def image_pull_case(self, failures, *, run_failure=False):
        import contextlib
        from run import IMAGE, local_store
        mirror = 'mirror.gcr.io/' + IMAGE
        calls, sleeps, pulled = [], [], []
        output = io.StringIO()
        failures = iter(failures)

        def docker(command, **kwargs):
            calls.append(command)
            if command[:2] == ['docker', 'pull']:
                self.assertIn(command[2], (mirror, IMAGE))
                self.assertEqual(command[2].split('@')[1], IMAGE.split('@')[1])
                self.assertNotIn('timeout', kwargs)
                result = next(failures, None)
                if not result:
                    pulled.append(command[2])
                return subprocess.CompletedProcess(command, 1 if result else 0, result or 'pulled digest\n')
            if command[:2] == ['docker', 'run']:
                self.assertEqual(len(pulled), 1, 'pull before starting a container')
                self.assertIn(pulled[0], command, 'run the successful digest-pinned reference')
                if run_failure:
                    raise subprocess.CalledProcessError(125, command, output='container runtime failed')
            return subprocess.CompletedProcess(command, 0)

        error = None
        with patch('run.subprocess.run', side_effect=docker), \
             patch('run.subprocess.check_output', return_value='127.0.0.1:18333'), \
             patch('run.request', return_value=(200, b'')), \
             patch('run.time.sleep', side_effect=sleeps.append), \
             contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            try:
                with local_store('offline-pull-test'):
                    pass
            except subprocess.CalledProcessError as caught:
                error = caught
        pulls = [c[2] for c in calls if c[:2] == ['docker', 'pull']]
        return pulls, calls, sleeps, output.getvalue(), error

    def test_mirror_digest_is_pulled_and_run_without_touching_hub(self):
        from run import IMAGE
        pulls, calls, sleeps, _, error = self.image_pull_case([])
        self.assertIsNone(error)
        self.assertEqual(pulls, ['mirror.gcr.io/' + IMAGE])
        self.assertEqual([c[1] for c in calls], ['pull', 'run', 'rm'])
        self.assertEqual(sleeps, [])

    def test_missing_mirror_digest_falls_back_to_same_digest_on_hub(self):
        from run import IMAGE
        pulls, calls, sleeps, output, error = self.image_pull_case(['manifest unknown\n'])
        self.assertIsNone(error)
        self.assertEqual(pulls, ['mirror.gcr.io/' + IMAGE, IMAGE])
        self.assertEqual([c[1] for c in calls], ['pull', 'pull', 'run', 'rm'])
        self.assertEqual(sleeps, [])
        self.assertIn('manifest unknown', output)

    def test_registry_permission_denial_falls_back_once_without_retry(self):
        from run import IMAGE
        for failure in ['denied: Permission denied for repository\n',
                        'Error response from daemon: denied: Permission denied for repository\n',
                        'permission denied\n']:
            with self.subTest(failure=failure):
                pulls, calls, sleeps, output, error = self.image_pull_case([failure])
                self.assertIsNone(error)
                self.assertEqual(pulls, ['mirror.gcr.io/' + IMAGE, IMAGE])
                self.assertEqual([c[1] for c in calls], ['pull', 'pull', 'run', 'rm'])
                self.assertEqual(sleeps, [])
                self.assertIn(failure, output)

    def test_only_429_retries_have_bounded_backoff_then_stop_before_run(self):
        from run import IMAGE
        for failure in ['unexpected status from GET request: 429 Too Many Requests\n',
                        'toomanyrequests: You have reached your unauthenticated pull rate limit\n']:
            with self.subTest(failure=failure):
                mirror_failure = 'mirror: ' + failure
                hub_failure = 'hub: ' + failure
                pulls, calls, sleeps, output, error = self.image_pull_case(
                    [mirror_failure] * 3 + [hub_failure] * 3)
                self.assertEqual(pulls, ['mirror.gcr.io/' + IMAGE] * 3 + [IMAGE] * 3)
                self.assertEqual(sleeps, [1, 2, 1, 2])
                self.assertIsNotNone(error)
                self.assertEqual(error.returncode, 1)
                self.assertEqual(error.output, hub_failure)
                self.assertEqual(error.cmd, ['docker', 'pull', IMAGE])
                self.assertEqual(output.count(mirror_failure), 3)
                self.assertEqual(output.count(hub_failure), 3)
                self.assertTrue(all(c[1] == 'pull' for c in calls))

    def test_last_allowed_429_attempt_can_succeed_on_either_registry(self):
        from run import IMAGE
        for prefix in ([], ['manifest unknown\n']):
            with self.subTest(hub=bool(prefix)):
                pulls, _, sleeps, _, error = self.image_pull_case(prefix + ['429 Too Many Requests\n'] * 2)
                self.assertIsNone(error)
                self.assertEqual(pulls, (['mirror.gcr.io/' + IMAGE] if prefix else []) +
                                 [IMAGE if prefix else 'mirror.gcr.io/' + IMAGE] * 3)
                self.assertEqual(sleeps, [1, 2])

    def test_hub_429_recovers_with_same_digest(self):
        from run import IMAGE
        pulls, _, sleeps, _, error = self.image_pull_case([
            'manifest unknown\n', '429 Too Many Requests\n'])
        self.assertIsNone(error)
        self.assertEqual(pulls, ['mirror.gcr.io/' + IMAGE, IMAGE, IMAGE])
        self.assertEqual(sleeps, [1])

    def test_non_429_registry_and_transport_errors_do_not_retry(self):
        from run import IMAGE
        for failure in ['502 Bad Gateway\n', 'net/http: TLS handshake timeout\n',
                        'unexpected EOF\n', 'unauthorized: authentication required\n',
                        'manifest unknown\n', 'unrecognized failure\n']:
            with self.subTest(failure=failure):
                pulls, _, sleeps, _, error = self.image_pull_case([failure] * 2)
                self.assertEqual(pulls, ['mirror.gcr.io/' + IMAGE, IMAGE])
                self.assertEqual(sleeps, [])
                self.assertIsNotNone(error)
                self.assertEqual(error.output, failure)

    def test_local_failures_stop_without_registry_fallback_or_retry(self):
        for failure in ['no space left on device\n',
                        'permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock\n',
                        'dial unix /var/run/docker.sock: connect: permission denied\n',
                        'Cannot connect to the Docker daemon\n']:
            with self.subTest(failure=failure):
                pulls, calls, sleeps, _, error = self.image_pull_case([failure])
                self.assertEqual(len(pulls), 1)
                self.assertEqual(len(calls), 1)
                self.assertEqual(sleeps, [])
                self.assertIsNotNone(error)
                self.assertEqual(error.returncode, 1)
                self.assertEqual(error.output, failure)
                self.assertEqual(error.cmd, calls[0])

    def test_pinned_image_pull_does_not_retry_container_start_failure(self):
        _, calls, sleeps, _, error = self.image_pull_case([], run_failure=True)
        self.assertEqual([c[1] for c in calls], ['pull', 'run', 'rm'])
        self.assertEqual(sleeps, [])
        self.assertIsNotNone(error)
        self.assertEqual(error.returncode, 125)

    def test_first_hop_release_accepts_native_inactive_fence_shape(self):
        from first_hop import assert_released_fence
        assert_released_fence({'active': False})

    def test_first_hop_release_rejects_active_or_stale_transaction(self):
        from first_hop import assert_released_fence
        for status in [{'active': True}, {'active': False, 'transactionId': None},
                       {'active': False, 'transactionId': 'old-fence'}]:
            with self.subTest(status=status), self.assertRaises(AssertionError):
                assert_released_fence(status)

    def test_first_hop_mode_requires_explicit_predecessor_and_candidate(self):
        args = parse_args(['candidate', '--predecessor', 'published36', '--fence-first-hop'])
        self.assertTrue(args.fence_first_hop)
        with self.assertRaises(SystemExit):
            parse_args(['candidate', '--fence-first-hop'])

    def test_first_hop_receipt_rejects_another_build_fence_root_or_inventory(self):
        import copy
        from first_hop import checked_receipt
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            stat = root.stat()
            runtime = {'revision': 'published36', 'features': ['s3-snapshots']}
            receipt = {'schemaVersion': 1, 'kind': 'flapjack_shutdown_inventory',
                'runtime': runtime, 'transactionId': 'owned-stop',
                'dataRoot': {'path': str(root.resolve()), 'device': stat.st_dev, 'inode': stat.st_ino},
                'inventory': [{'indexId': 'docs', 'documentCount': 2}]}
            checked_receipt(receipt, runtime, 'owned-stop', root, 2)
            for key, wrong in [('schemaVersion', True), ('runtime', {'revision': 'another-build'}),
                    ('transactionId', 'another-stop'), ('dataRoot', {**receipt['dataRoot'], 'inode': stat.st_ino + 1}),
                    ('inventory', [{'indexId': 'docs', 'documentCount': 1}])]:
                broken = copy.deepcopy(receipt)
                broken[key] = wrong
                with self.subTest(key=key), self.assertRaises(AssertionError):
                    checked_receipt(broken, runtime, 'owned-stop', root, 2)

    def test_first_hop_pair_rejects_stopped_or_different_identity_and_pending_promotion(self):
        import copy
        from first_hop import pair
        writer = {'identity': 'same', 'state': 'writer', 'promotion_intent': None,
            'promotion_number': 1, 'writer_id': 'writer', 'last_applied_slot': 2, 'source_seq': 1}
        following = {**writer, 'state': 'following'}
        with patch('first_hop.caught_up', return_value=[writer, following]):
            self.assertEqual(len(pair(None, None)), 2)
        for key, wrong in [('state', 'needs_rebuild'), ('identity', 'other'), ('promotion_intent', 2)]:
            broken = copy.deepcopy(following)
            broken[key] = wrong
            with self.subTest(key=key), patch('first_hop.caught_up', return_value=[writer, broken]), self.assertRaises(AssertionError):
                pair(None, None)

    def test_handoff_selects_two_release_binaries_without_fault_injection(self):
        args = parse_args(['candidate', '--predecessor', 'published'])
        self.assertEqual(args.predecessor, 'published')
        with patch('run.subprocess.check_output', return_value=json.dumps({'profile':'release','features':['vector-search']})):
            self.assertEqual(binary_info(Path('candidate'), require_release=True, require_fault_injection=False)['profile'], 'release')
        with patch('run.subprocess.check_output', return_value=json.dumps({'profile':'debug','features':[]})):
            with self.assertRaises(ValueError):
                binary_info(Path('candidate'), require_release=True, require_fault_injection=False)

    def test_handoff_dispatch_uses_the_two_exact_binaries_and_not_the_fault_suite(self):
        import contextlib
        from run import run
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            store = SimpleNamespace(run_prefix='local-run', region='us-east-1')
            with patch('run.binary_info', return_value={'profile':'release'}) as info, \
                 patch('run.local_store', return_value=contextlib.nullcontext(store)), \
                 patch('handoff.run_handoff', return_value={'passed':True}) as handoff, \
                 contextlib.redirect_stdout(io.StringIO()):
                code = run([str(root/'candidate'), '--predecessor', str(root/'old'),
                            '--rollback-mode', 'restore_pre_upgrade_backup',
                            '--work-dir', str(root/'work'), '--output', str(root/'output')])
            self.assertEqual(code, 0)
            handoff.assert_called_once_with(root/'old', root/'candidate', store, root/'output', root/'work',
                                           rollback_mode='restore_pre_upgrade_backup')
            self.assertEqual(len(info.call_args_list), 2)
            self.assertTrue(all(call.args[1] is True and call.kwargs == {'require_fault_injection':False}
                                for call in info.call_args_list))

    def check_crash_snapshot_archive(self, *, committed=46, cursor=44, response_contents=46, response_cursor=44, slot=8, response_slot=8):
        import ast, tarfile
        source=Path(__file__).with_name('http_proof.py')
        tree=ast.parse(source.read_text(),filename=str(source))
        proof=next(node for node in tree.body if isinstance(node,ast.ClassDef) and node.name=='Proof')
        method=next(node for node in proof.body if isinstance(node,ast.FunctionDef) and node.name=='test_1_continuous_writes_sigkill_disk_loss_snapshot_replay')
        archive=next(node for node in method.body if isinstance(node,ast.With) and isinstance(node.items[0].context_expr,ast.Call) and isinstance(node.items[0].context_expr.func,ast.Attribute) and node.items[0].context_expr.func.attr=='open')
        data=io.BytesIO()
        with tarfile.open(fileobj=data,mode='w:gz') as tar:
            for name,body in [('committed_seq',str(committed).encode()),('ha-snapshot.json',json.dumps({'cursor':{'source_seq':cursor,'slot':slot}}).encode())]:
                entry=tarfile.TarInfo(name);entry.size=len(body);tar.addfile(entry,io.BytesIO(body))
        scope={'self':self,'tarfile':tarfile,'io':io,'json':json,'snapshot':data.getvalue(),
               'snap':{'contents_seq':response_contents,'source_seq':response_cursor,'log_number':response_slot}}
        # Execute the native crash test's real tar parsing and assertions.
        exec(compile(ast.Module(body=[archive],type_ignores=[]),str(source),'exec'),scope)

    def test_crash_snapshot_accepts_exact_contents_ahead_of_replay_cursor(self):
        self.check_crash_snapshot_archive()

    def test_crash_snapshot_accepts_equal_contents_and_cursor(self):
        self.check_crash_snapshot_archive(committed=44,response_contents=44)

    def test_crash_snapshot_rejects_wrong_contents_position(self):
        with self.assertRaises(AssertionError):
            self.check_crash_snapshot_archive(response_contents=45)

    def test_crash_snapshot_rejects_wrong_replay_cursor(self):
        with self.assertRaises(AssertionError):
            self.check_crash_snapshot_archive(response_cursor=43)

    def test_crash_snapshot_rejects_cursor_beyond_archived_contents(self):
        with self.assertRaises(AssertionError):
            self.check_crash_snapshot_archive(committed=43,response_contents=43)

    def test_crash_snapshot_rejects_wrong_log_slot(self):
        with self.assertRaises(AssertionError):
            self.check_crash_snapshot_archive(response_slot=9)

    def test_large_confirmed_batch_waits_for_publication_before_returning(self):
        import large
        with patch('large.request', return_value=(200,b'{"taskID":17}',{})), \
             patch('large.wait_for_published', create=True) as wait:
            large.confirmed_batch('http://local', {'requests': []}, [])
            wait.assert_called_once_with('http://local', 17)

    def test_snapshot_api_retries_busy_and_give_up_but_other_calls_do_not(self):
        from step1_probe import api
        replies = [(409, b'busy', {}), (503, b'capture gave up', {}), (200, b'{"source_seq":3}', {})]
        with patch('step1_probe.request', side_effect=replies) as send, patch('step1_probe.time.sleep'):
            self.assertEqual(api('http://local-engine', '/1/indexes/docs/snapshot', 'POST', {}), {'source_seq': 3})
            self.assertEqual(send.call_count, 3)
            self.assertTrue(all(call.args == send.call_args_list[0].args for call in send.call_args_list))
        with patch('step1_probe.request', return_value=(503,b'busy',{})) as send:
            with self.assertRaises(AssertionError):
                api('http://local-engine', '/1/indexes/docs/query', 'POST', {})
            send.assert_called_once()


    def test_local_store_cases_fit_one_collection_without_prefix_crossover(self):
        from stores import LocalStore
        store=LocalStore('http://local.invalid','run-only')
        buckets=set()
        def create(path,method='GET',body=None,headers=None):
            self.assertEqual(method,'PUT')
            if path not in buckets and buckets:return (503,b'no free volumes',{})
            buckets.add(path);return (200,b'',{})
        with patch.object(store,'request',side_effect=create) as send:
            cases=[store.case('case-'+str(number)) for number in range(180)]
        self.assertEqual(len({bucket for bucket,_ in cases}),1)
        self.assertEqual(len({prefix for _,prefix in cases}),180)
        self.assertTrue(all(prefix.startswith('run-only/case-') for _,prefix in cases))
        self.assertEqual(send.call_count,1,'local cases must not allocate one collection per test')

    def test_local_store_explicit_alternate_bucket_preserves_cross_bucket_proof(self):
        from stores import LocalStore
        store=LocalStore('http://local.invalid','run-only')
        with patch.object(store,'request',return_value=(200,b'',{})) as send:
            primary,prefix=store.case('ordinary')
            alternate,other=store.isolated_bucket_case('alternate')
            again,_=store.case('another')
        self.assertNotEqual(primary,alternate)
        self.assertEqual(again,primary)
        self.assertNotEqual(prefix,other)
        self.assertEqual(send.call_count,2)

    def test_local_store_failed_bucket_create_is_not_cached(self):
        from stores import LocalStore
        store=LocalStore('http://local.invalid','run-only')
        with patch.object(store,'request',side_effect=[(503,b'not ready',{}),(200,b'',{})]) as send:
            with self.assertRaises(RuntimeError):store.case('first')
            bucket,prefix=store.case('second')
        self.assertEqual(send.call_args_list[0].args,send.call_args_list[1].args)
        self.assertEqual(prefix,'run-only/second')

    def test_startup_promotion_retries_same_intent_after_retryable_503(self):
        from step1_probe import ensure_writer
        engine=SimpleNamespace(base='http://engine')
        state={'role':'follower','promotion_number':6,'promotion_intent':7}
        success={'role':'writer','promotion_number':7}
        replies=[(200,json.dumps(state).encode(),{}),
                 (503,b'promotion not confirmed',{}),
                 (503,b'promotion not confirmed',{}),
                 (200,json.dumps(success).encode(),{})]
        with patch('step1_probe.request',side_effect=replies) as send, patch('step1_probe.time.sleep'):
            self.assertEqual(ensure_writer(engine),success)
        posts=send.call_args_list[1:]
        self.assertEqual(len(posts),3)
        self.assertTrue(all(call==posts[0] for call in posts),'retry must preserve the exact promotion request')
        self.assertEqual(posts[0].args[2],{'tenant_id':'docs','promotion_number':7})

    def test_startup_promotion_does_not_retry_terminal_status(self):
        from step1_probe import ensure_writer
        state={'role':'follower','promotion_number':0}
        with patch('step1_probe.request',side_effect=[(200,json.dumps(state).encode(),{}),(409,b'refused',{})]) as send:
            with self.assertRaises(AssertionError):ensure_writer(SimpleNamespace(base='http://engine'))
        self.assertEqual(send.call_count,2)

    def test_startup_promotion_retry_is_bounded(self):
        from step1_probe import ensure_writer
        state={'role':'follower','promotion_number':0}
        with patch('step1_probe.request',side_effect=[(200,json.dumps(state).encode(),{}),(503,b'not confirmed',{})]) as send, patch('step1_probe.time.monotonic',side_effect=[0,16]):
            with self.assertRaises(AssertionError):ensure_writer(SimpleNamespace(base='http://engine'))
        self.assertEqual(send.call_count,2)

    def test_replica_startup_fixture_waits_for_published_settings_before_shutdown(self):
        from revision_proof import RevisionProof
        case=RevisionProof('test_revision_virtual_replicas_refused_at_startup')
        folder=tempfile.TemporaryDirectory(prefix='ha-replica-fixture-')
        self.addCleanup(folder.cleanup)
        case.root=Path(folder.name)
        published=False
        enabled=SimpleNamespace(base='http://enabled',close=Mock())
        class PublishedFixtureClosed(Exception):
            pass
        def close_disabled():
            self.assertTrue(published,'fixture closed before replica settings published')
            # This offline control ends at its publication/shutdown boundary.
            raise PublishedFixtureClosed
        disabled=SimpleNamespace(base='http://disabled',close=close_disabled)
        task_reads=[]
        seed_reads=[]
        def seed_publication(base,path,method='GET',body=None):
            self.assertEqual(base,enabled.base)
            self.assertIn(path,('/1/indexes/docs/task/1','/1/indexes/second/task/1'))
            seed_reads.append(path)
            return {'status':'published'}
        def api(base,path,method='GET',body=None):
            nonlocal published
            self.assertEqual(base,disabled.base)
            if method=='PUT':
                self.assertEqual(body,{'replicas':['virtual(docs_replica)']})
                return {'taskID':101}
            if path=='/1/indexes/docs/task/101':
                task_reads.append(path)
                published=len(task_reads)==2
                return {'status':'published' if published else 'notPublished'}
            self.assertEqual(path,'/1/indexes/docs/settings')
            return {'replicas':['virtual(docs_replica)']}
        with patch.object(case,'engine',side_effect=[enabled,disabled]) as engines, \
             patch.object(case,'batch',return_value=(200,b'{"taskID":1}',{})), patch('revision_proof.request',return_value=(409,json.dumps({'message':'This operation is not available on a high-availability index'}).encode(),{})) as refused, \
             patch('large.api',side_effect=seed_publication), \
             patch('revision_proof.api',side_effect=api), patch('revision_proof.time.sleep'):
            with self.assertRaises(PublishedFixtureClosed):
                case.test_revision_virtual_replicas_refused_at_startup()
        self.assertEqual(engines.call_count,2)
        refused.assert_called_once_with(enabled.base+'/1/indexes/docs/settings','PUT',{'replicas':['virtual(docs_replica)']})
        enabled.close.assert_called_once()
        self.assertEqual(len(task_reads),2)
        self.assertEqual(seed_reads,['/1/indexes/docs/task/1','/1/indexes/second/task/1'])

    def test_publication_wait_uses_the_requested_tenant_before_returning(self):
        from large import wait_for_published
        with patch('large.api',side_effect=[{'status':'notPublished'},{'status':'published'}]) as read, patch('large.time.sleep'):
            wait_for_published('http://owned',7,tenant='second',timeout=15)
        self.assertEqual(read.call_count,2)
        read.assert_called_with('http://owned','/1/indexes/second/task/7')

    def test_configuration_snapshot_key_file_is_documented_as_refused(self):
        document=(Path(__file__).resolve().parents[2]/'docs2/3_IMPLEMENTATION/HA_S3_LOG_SLICE1.md').read_text()
        configuration=document.split('## Configuration',1)[1].split('\n## ',1)[0]
        paragraphs=[p for p in configuration.split('\n\n')
                    if 'snapshot key-file' in p or 'FLAPJACK_SNAPSHOT_KEY_FILE' in p]
        self.assertTrue(paragraphs,'configuration must state the snapshot-key constraint')
        for paragraph in paragraphs:
            self.assertIn('refus',paragraph.lower(),paragraph)

    def setUp(self):
        # Offline tests must neither depend on nor print the operator's actual
        # credentials/profile configuration, including in assertion failures.
        sandbox = tempfile.TemporaryDirectory(prefix="ha-offline-home-")
        self.addCleanup(sandbox.cleanup)
        env = {"AWS_EC2_METADATA_DISABLED": "true", "HOME": sandbox.name, "PATH": os.defpath}
        if os.environ.get("HA_TEST_BINARY"):
            env["HA_TEST_BINARY"] = os.environ["HA_TEST_BINARY"]
        guard = patch.dict(os.environ, env, clear=True)
        guard.start()
        self.addCleanup(guard.stop)

    def test_review_loaded_latency_keeps_503_separate_from_success_samples(self):
        from large import loaded_write_latency
        observations = []
        with patch("large.request", side_effect=[(503, b"paused", {})]+[(200, b'{"taskID":1}', {})]*120) as send, patch("large.time.sleep"), patch('large.wait_for_published'):
            result = loaded_write_latency("http://local", 1024, observations)
        self.assertEqual(send.call_count, 121)
        self.assertEqual(result["samples"], 100)
        self.assertEqual(result["refused_requests"], 1)
        self.assertEqual(len(observations), 121)
        self.assertEqual(observations[0]["status"], 503)

    def test_review_large_ingest_retries_identical_503_and_records_refusal(self):
        from large import confirmed_batch
        body = {"requests": [{"action": "addObject", "body": document(1, 1024)}]}
        refusals = []
        with patch("large.request", side_effect=[(503, b"Index is temporarily unavailable", {}), (200, b'{"taskID":1}', {})]) as send, patch("large.time.sleep"), patch('large.wait_for_published') as wait:
            confirmed_batch("http://local", body, refusals)
        self.assertEqual(send.call_count, 2)
        self.assertEqual(send.call_args_list[0], send.call_args_list[1])
        self.assertEqual(refusals[0]["status"], 503)
        wait.assert_called_once_with('http://local', 1)

    def test_revision_large_mode_can_disable_snapshot_probe_writes(self):
        import large
        class StopAfterFirstWrite(Exception): pass
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp);output=root/'out'
            store=Mock();store.case.return_value=('local','case');store.env.return_value={};store.region='us-east-1'
            def engine(binary,folder,env,startup_timeout):
                log=Path(str(folder)+'.log').open('wb')
                return SimpleNamespace(base='http://local',process=Mock(),log=log,close=log.close)
            snapshot=json.dumps({'size_bytes':1,'write_quiesce_ms':1}).encode()
            with patch('large.Engine',side_effect=engine), patch('large.ensure_writer') as promote, patch('large.PeakMemory') as peak, patch('large.loaded_write_latency',return_value={}), patch('large.confirmed_batch',side_effect=[None,StopAfterFirstWrite()]), patch('large.request_snapshot',return_value=(200,snapshot,{})), patch('large.request',return_value=(200,b'{"taskID":1}',{})), patch('large.wait_for_published'), patch('large.threading.Thread') as thread:
                peak.return_value.__enter__.return_value.result.return_value={}
                thread.return_value.is_alive.return_value=False
                with self.assertRaises(StopAfterFirstWrite):
                    large.run_large(Path('unused'),store,output,1,1024,'sampled',root/'work',tail_writes=1,small_records=True,probe_writes=False)
                thread.return_value.start.assert_not_called()
                promote.assert_called_once()
                record=json.loads((output/'first-write-after-snapshot.json').read_text())
                self.assertFalse(record['snapshot_probes_enabled'])
                ingest=json.loads((output/'ingest-measurements.json').read_text())
                self.assertEqual(ingest['refusal_counts'],{'ambiguous_ack':0,'index_paused':0,'other_503':0})

    def test_revision_container_uses_hard_limit_no_swap_and_kernel_counters(self):
        from container_engine import ContainerEngine
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            ContainerEngine.output=root
            ContainerEngine.network='local-test-network'
            self.addCleanup(ContainerEngine.live.clear)
            def response(args,**kwargs):
                if args[1]=='port':return '127.0.0.1:7700\n'
                return '123456\nlow 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n1572864000\n0\n'
            with patch('container_engine.subprocess.run') as run, patch('container_engine.subprocess.check_output',side_effect=response), patch('container_engine.request',return_value=(200,b'{}',{})):
                engine=ContainerEngine(Path('unused'),root/'data',{})
                engine.status.write_text('0')
                values=engine.capture_memory('ingest')
                engine.close()
                arguments=run.call_args_list[0].args[0]
                self.assertNotIn('--no-auth',arguments[-1])
                self.assertTrue(any(arg.startswith('FLAPJACK_ADMIN_KEY=') for arg in arguments))
                self.assertIn('--memory=1500m',arguments)
                self.assertIn('--memory-swap=1500m',arguments)
                self.assertEqual(values['peak_memory_bytes'],123456)
                self.assertEqual(values['memory_events']['oom_kill'],0)
                self.assertEqual(values['memory_swap_max'],0)
                self.assertTrue(values['exact_kernel_high_water'])

    def test_revision_ingest_counts_ambiguous_and_paused_separately(self):
        from large import confirmed_batch
        refusals=[]
        with patch("large.request", side_effect=[
            (503,b'{"message":"HA write confirmation deadline expired"}',{'x-flapjack-write-ambiguous':'true'}),
            (503,b'{"message":"Index is temporarily unavailable"}',{}),(200,b'{"taskID":1}',{})]), patch("large.time.sleep"), patch('large.wait_for_published') as wait:
            confirmed_batch('http://local',{},refusals)
        self.assertEqual([row['kind'] for row in refusals],['ambiguous_ack','index_paused'])
        wait.assert_called_once_with('http://local',1)

    def test_review_small_record_mode_and_disk_work_directory(self):
        args = parse_args(['--small-records'])
        self.assertTrue(args.large)
        self.assertEqual(args.document_bytes, 1024)
        self.assertEqual(args.documents * args.document_bytes, 1024 ** 3)
        self.assertEqual(args.tail_writes, 5000)
        self.assertIsNotNone(parse_args([]).work_dir)

    def test_default_large_payload_is_one_gib_and_generator_is_exact(self):
        args = parse_args([])
        self.assertEqual(args.store, "seaweedfs")
        self.assertEqual(args.documents * args.document_bytes, 1024 ** 3)
        for size in [128, 1024, 65536]:
            self.assertEqual(len(json.dumps(document(7, size)).encode()), size)
            self.assertEqual(document(7, size), document(7, size))
            self.assertNotEqual(document(7, size)["payload"], document(8, size)["payload"])

    def test_engine_does_not_inherit_deployment_peers_or_data_configuration(self):
        from step1_probe import Engine
        with tempfile.TemporaryDirectory() as tmp, \
             patch.dict(os.environ, {"FLAPJACK_BOOTSTRAP_PEER": "https://example.invalid", "FLAPJACK_DATA_DIR": "/not-test-data",
                                     "FLAPJACK_SNAPSHOT_KEY_FILE": "/not-a-test-key", "FLAPJACK_LOG_FORMAT": "json"}), \
             patch("step1_probe.subprocess.Popen") as spawn, \
             patch("step1_probe.request", return_value=(200, b"", {})):
            process = spawn.return_value
            process.poll.return_value = None
            def start_child(*args, **kwargs):
                kwargs["stdout"].write(b"Local: http://127.0.0.1:19876\n")
                kwargs["stdout"].flush()
                return process
            spawn.side_effect = start_child
            engine = Engine(Path("unused"), Path(tmp) / "data", {"FLAPJACK_HA_S3_LOG": "1"})
            try:
                child_env = spawn.call_args.kwargs["env"]
                self.assertNotIn("FLAPJACK_BOOTSTRAP_PEER", child_env)
                self.assertNotIn("FLAPJACK_DATA_DIR", child_env)
                self.assertNotIn("FLAPJACK_SNAPSHOT_KEY_FILE", child_env)
                self.assertEqual(child_env["FLAPJACK_LOG_FORMAT"], "text")
                self.assertEqual(engine.base, "http://127.0.0.1:19876")
                self.assertIn("127.0.0.1:0", spawn.call_args.args[0])
            finally:
                engine.close()

    def test_kernel_counter_captures_high_water_not_end_rss(self):
        with tempfile.TemporaryDirectory() as tmp:
            process = Path(tmp) / "42"
            process.mkdir()
            (process / "clear_refs").touch()
            (process / "status").write_text("VmRSS: 10 kB\nVmHWM: 10 kB\n")
            with PeakMemory(42, "kernel", Path(tmp)) as peak:
                self.assertEqual((process / "clear_refs").read_text(), "5\n")
                (process / "status").write_text("VmRSS: 12 kB\nVmHWM: 200 kB\n")
            self.assertEqual(peak.result()["peak_rss_bytes"], 200 * 1024)
            self.assertTrue(peak.result()["exact_kernel_high_water"])

    def test_sampled_fallback_is_labelled_and_keeps_maximum(self):
        values = iter([10, 200, 20, 20, 20, 20, 20])
        with PeakMemory(42, "sampled", sampler=lambda: next(values, 20)) as peak:
            time.sleep(.03)
        self.assertEqual(peak.result()["peak_rss_bytes"], 200)
        self.assertFalse(peak.result()["exact_kernel_high_water"])

    def test_credential_file_is_private_atomic_refresh_and_unlinked(self):
        frozen = SimpleNamespace(access_key="local-test", secret_key="local-secret", token="local-token")
        credentials = SimpleNamespace(get_frozen_credentials=lambda: frozen)
        bridge = CredentialFile(credentials, interval=3600)
        path = bridge.path
        try:
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertEqual(path.parent.stat().st_mode & 0o777, 0o700)
            self.assertIn("aws_session_token=local-token", path.read_text())
            frozen.token = "refreshed-local-token"
            bridge.refresh()
            self.assertIn("aws_session_token=refreshed-local-token", path.read_text())
            env = bridge.env()
            self.assertIsNone(env["AWS_ACCESS_KEY_ID"])
            self.assertEqual(env["AWS_SHARED_CREDENTIALS_FILE"], str(path))
        finally:
            bridge.close()
        self.assertFalse(path.exists())

    def test_real_mode_uses_sdk_chain_without_a_local_endpoint(self):
        fake_credentials = Mock()
        fake_credentials.get_frozen_credentials.return_value = SimpleNamespace(access_key="local-test", secret_key="local-secret", token="local-token")
        session = Mock()
        session.get_credentials.return_value = fake_credentials
        with patch.dict(os.environ, {"HA_TEST_S3_BUCKET": "test-bucket", "HA_TEST_S3_REGION": "us-east-1", "HA_TEST_S3_PREFIX": "ha/runs"}, clear=True), \
             patch("botocore.session.get_session", return_value=session), \
             patch("socket.socket.connect", side_effect=AssertionError("network forbidden")):
            store = S3Store("unit-run")
            try:
                session.get_credentials.assert_called_once_with()
                kwargs = session.create_client.call_args.kwargs
                self.assertEqual(kwargs["region_name"], "us-east-1")
                self.assertNotIn("aws_access_key_id", kwargs)
                self.assertNotIn("endpoint_url", kwargs)
                self.assertTrue(kwargs["config"].ignore_configured_endpoint_urls)
                self.assertEqual(store.case("case"), ("test-bucket", "ha/runs/unit-run/case"))
                self.assertIsNone(store.env()["FLAPJACK_S3_ENDPOINT"])
                session.create_client.return_value.create_bucket.assert_not_called()
            finally:
                store.close()

    def test_sdk_adapter_preserves_condition_and_rejects_prefix_escape(self):
        import botocore.session
        from botocore.response import StreamingBody
        from botocore.stub import Stubber
        client = botocore.session.get_session().create_client("s3", region_name="us-east-1",
            aws_access_key_id="local-test", aws_secret_access_key="local-secret", endpoint_url="http://127.0.0.1:9")
        store = S3Store.__new__(S3Store)
        store.client, store.bucket, store.run_prefix = client, "test-bucket", "ha/run"
        args = {"Bucket": "test-bucket", "Key": "ha/run/case/log/id/1"}
        try:
            with Stubber(client) as stub, patch("socket.socket.connect", side_effect=AssertionError("network forbidden")):
                stub.add_client_error("put_object", "PreconditionFailed", http_status_code=412,
                    expected_params={**args, "Body": b"same-bytes", "IfNoneMatch": "*"})
                stub.add_response("get_object", {"Body": StreamingBody(io.BytesIO(b"same-bytes"), 10), "ResponseMetadata": {"HTTPStatusCode": 200}}, args)
                stub.add_client_error("get_object", "NoSuchKey", http_status_code=404, expected_params=args)
                self.assertEqual(store.request("/test-bucket/ha/run/case/log/id/1", "PUT", b"same-bytes", {"If-None-Match": "*"})[0], 412)
                self.assertEqual(store.request("/test-bucket/ha/run/case/log/id/1")[1], b"same-bytes")
                self.assertEqual(store.request("/test-bucket/ha/run/case/log/id/1")[0], 404)
                with self.assertRaises(ValueError):
                    store.request("/test-bucket/unrelated/customer-data")
                stub.assert_no_pending_responses()
        finally:
            client.close()

    def test_presigned_put_offline_reproduction_preserves_condition(self):
        # Literal reproduction of the real-S3 proxy failure. No provider chain,
        # credentials or SDK network call is needed to exercise this adapter.
        store = S3Store.__new__(S3Store)
        store.bucket, store.run_prefix, store.client = "test-bucket", "ha/run", Mock()
        store.client.put_object.return_value = {"ResponseMetadata": {"HTTPStatusCode": 200}}
        with patch("socket.socket.connect", side_effect=AssertionError("network forbidden")):
            status, _, _ = store.request(
                "/test-bucket/ha/run/snapshot.tar.gz?X-Amz-Algorithm=AWS4-HMAC-SHA256",
                "PUT", b"fixture", {"If-None-Match": "*", "Content-Type": "application/gzip"})
        self.assertEqual(status, 200)
        store.client.put_object.assert_called_once_with(Bucket="test-bucket", Key="ha/run/snapshot.tar.gz",
            Body=b"fixture", IfNoneMatch="*", ContentType="application/gzip")

    def test_sdk_presigned_put_resigns_and_preserves_bytes_headers_and_412(self):
        import botocore.session
        from botocore.config import Config
        from botocore.stub import Stubber
        client = botocore.session.get_session().create_client("s3", region_name="us-east-1",
            aws_access_key_id="local-test", aws_secret_access_key="local-secret", aws_session_token="local-token",
            endpoint_url="http://127.0.0.1:9", config=Config(signature_version="s3v4", s3={"addressing_style":"path"}))
        self.addCleanup(client.close)
        store = S3Store.__new__(S3Store)
        store.client, store.bucket, store.run_prefix = client, "test-bucket", "ha/run"
        params = {"Bucket":"test-bucket", "Key":"ha/run/snapshot.tar.gz", "IfNoneMatch":"*",
                  "ContentType":"application/gzip", "ServerSideEncryption":"AES256"}
        with Stubber(client) as stub, patch("socket.socket.connect", side_effect=AssertionError("network forbidden")):
            url = client.generate_presigned_url("put_object", Params=params, ExpiresIn=1800, HttpMethod="PUT")
            self.assertIn("X-Amz-Security-Token=", url)
            stub.add_response("put_object", {"ResponseMetadata":{"HTTPStatusCode":200}}, {**params,"Body":b"same-bytes"})
            stub.add_client_error("put_object", "PreconditionFailed", http_status_code=412, expected_params={**params,"Body":b"same-bytes"})
            headers = {"If-None-Match":"*", "Content-Type":"application/gzip", "x-amz-server-side-encryption":"AES256"}
            self.assertEqual(store.request(url,"PUT",b"same-bytes",headers)[0],200)
            self.assertEqual(store.request(url,"PUT",b"same-bytes",headers)[0],412)
            stub.assert_no_pending_responses()

    def test_sdk_object_queries_cannot_change_operation_or_escape_scope(self):
        store = S3Store.__new__(S3Store)
        store.bucket, store.run_prefix, store.client = "test-bucket", "ha/run", Mock()
        cases = [("PUT", "/test-bucket/ha/run/snapshot.tar.gz"+query) for query in [
            "?uploadId=other", "?partNumber=1", "?versionId=old", "?acl=",
            "?X-Amz-Algorithm=AWS4-HMAC-SHA256&tagging=",
            "?X-Amz-Date=one&X-Amz-Date=two", "?X-Amz-Security-Token=",
            "?X-Amz-Algorithm=other", "?X-Amz-Algorithm"]]
        cases += [("GET", "/test-bucket/ha/run/snapshot.tar.gz?X-Amz-Algorithm=AWS4-HMAC-SHA256"),
                  ("PUT", "/other-bucket/ha/run/snapshot.tar.gz?X-Amz-Algorithm=AWS4-HMAC-SHA256"),
                  ("PUT", "/test-bucket/ha/run-other/snapshot.tar.gz?X-Amz-Algorithm=AWS4-HMAC-SHA256")]
        with patch("socket.socket.connect", side_effect=AssertionError("network forbidden")):
            for method,path in cases:
                with self.subTest(method=method,path=path), self.assertRaises(ValueError):
                    store.request(path,method,b"fixture",{"If-None-Match":"*"})
        self.assertEqual(store.client.mock_calls, [])

    def test_snapshot_timeout_fixture_seeds_and_publishes_before_timed_subject(self):
        import inspect
        from unittest.mock import call
        engines = []
        seeded = published = uploaded = False
        task_reads = 0
        proxy = SimpleNamespace(base='http://proxy', mode='normal', close=Mock())

        def make_engine(binary, folder, env):
            self.assertTrue(binary.is_absolute())
            if env.get('FLAPJACK_REQUEST_TIMEOUT_SECS') == '1':
                self.assertTrue(published, 'seed must publish before starting the one-second subject')
                self.assertTrue(engines[0].closed, 'setup must stop before the subject starts')
            engine = SimpleNamespace(base=f'http://fixture-{len(engines)}', env=env.copy(),
                                     closed=False, process=Mock())
            def close():
                engine.closed = True
            engine.close = close
            engines.append(engine)
            return engine

        def api(base, path, method='GET', body=None):
            nonlocal seeded, published, uploaded, task_reads
            engine = next(e for e in engines if e.base == base)
            if path == '/internal/ha/promote':
                return {}
            if path == '/1/indexes/docs/batch':
                self.assertNotEqual(engine.env.get('FLAPJACK_REQUEST_TIMEOUT_SECS'), '1',
                                    'unrelated seed must not consume the snapshot HTTP budget')
                self.assertFalse(seeded, 'seed must not be retried')
                seeded = True
                return {'taskID': 7}
            if path == '/1/indexes/docs/task/7':
                task_reads += 1
                published = task_reads == 2
                return {'status': 'published' if published else 'notPublished'}
            if path == '/1/indexes/docs/snapshot':
                self.assertEqual(engine.env['FLAPJACK_REQUEST_TIMEOUT_SECS'], '1')
                self.assertEqual(proxy.mode, 'snapshot_delay')
                self.assertTrue(published)
                proxy.store.client.put_object(Bucket='test-bucket', Key='ha/run/case/snapshot.tar.gz',
                                              Body=b'saved-snapshot', IfNoneMatch='*', ContentType='application/gzip')
                uploaded = True
                return {'write_quiesce_ms': 1, 'source_seq': 1, 'contents_seq': 1}
            self.assertEqual(path, '/1/indexes/docs/one')
            self.assertTrue(uploaded)
            return {'marker': 'saved'}

        def make_proxy(store):
            proxy.store = store
            return proxy

        case = HarnessTests('test_native_presigned_snapshot_delay_and_restore_through_offline_sdk_proxy')
        self.addCleanup(case.doCleanups)
        native = inspect.unwrap(type(case).test_native_presigned_snapshot_delay_and_restore_through_offline_sdk_proxy)
        with patch.dict(os.environ, {'HA_TEST_BINARY': '/fixture/engine'}), \
             patch('step1_probe.Engine', side_effect=make_engine), patch('step1_probe.api', side_effect=api), \
             patch('http_proof.Proxy', side_effect=make_proxy), \
             patch('time.monotonic', side_effect=range(0, 100, 2)), patch('time.sleep'):
            native(case)
        self.assertEqual(len(engines), 3, 'setup, timed snapshot subject, fresh restore')
        self.assertEqual(task_reads, 2)
        self.assertTrue(all(e.closed for e in engines))
        self.assertEqual(proxy.store.client.put_object.call_args_list,
                         [call(Bucket='test-bucket', Key='ha/run/case/snapshot.tar.gz', Body=b'saved-snapshot',
                               IfNoneMatch='*', ContentType='application/gzip')])

    @unittest.skipUnless(os.environ.get("HA_TEST_BINARY"), "set HA_TEST_BINARY for native snapshot SDK-proxy coverage")
    def test_native_presigned_snapshot_delay_and_restore_through_offline_sdk_proxy(self):
        from botocore.exceptions import ClientError
        from botocore.response import StreamingBody
        from http_proof import Proxy
        from step1_probe import Engine, api
        import threading
        objects, lock = {}, threading.Lock()
        def failure(code,status):
            return ClientError({"Error":{"Code":code},"ResponseMetadata":{"HTTPStatusCode":status}},"fixture")
        def put(**args):
            self.assertEqual(args['Bucket'],'test-bucket')
            self.assertEqual(args['IfNoneMatch'],'*')
            with lock:
                if args['Key'] in objects:raise failure('PreconditionFailed',412)
                objects[args['Key']]=args['Body']
            return {'ResponseMetadata':{'HTTPStatusCode':200}}
        def get(**args):
            with lock:value=objects.get(args['Key'])
            if value is None:raise failure('NoSuchKey',404)
            return {'Body':StreamingBody(io.BytesIO(value),len(value)),'ResponseMetadata':{'HTTPStatusCode':200}}
        def listing(**args):
            with lock:keys=[key for key in objects if key.startswith(args['Prefix'])]
            return {'IsTruncated':False,'Contents':[{'Key':key,'Size':len(objects[key]),'LastModified':datetime(2026,11,27,tzinfo=timezone.utc),'ETag':'"fixture"'} for key in keys]}
        store=S3Store.__new__(S3Store)
        store.bucket,store.region,store.run_prefix='test-bucket','us-east-1','ha/run'
        store.client=Mock(put_object=Mock(side_effect=put),get_object=Mock(side_effect=get),list_objects_v2=Mock(side_effect=listing))
        proxy=Proxy(store);self.addCleanup(proxy.close)
        work=Path('target/ha-offline-work').resolve();work.mkdir(parents=True,exist_ok=True)
        with tempfile.TemporaryDirectory(dir=work) as tmp, patch('botocore.httpsession.URLLib3Session.send',side_effect=AssertionError('SDK network forbidden')):
            root=Path(tmp);proxy.data_root=root/'data'
            env={**store.env(proxy),'FLAPJACK_S3_BUCKET':store.bucket,'FLAPJACK_S3_REGION':store.region,
                 'FLAPJACK_HA_S3_LOG':'1','FLAPJACK_HA_S3_PREFIX':'ha/run/case',
                 'FLAPJACK_HA_INDEX_IDENTITIES':'{"docs":"unique-docs"}',
                 'FLAPJACK_SNAPSHOT_INTERVAL':'0','FLAPJACK_REQUEST_TIMEOUT_SECS':'1'}
            binary=Path(os.environ['HA_TEST_BINARY']).resolve()
            # Seed publication is setup, not the one-second snapshot timeout subject.
            setup_env={k:v for k,v in env.items() if k!='FLAPJACK_REQUEST_TIMEOUT_SECS'}
            setup=Engine(binary,root/'data',setup_env)
            try:
                api(setup.base,'/internal/ha/promote','POST',{'tenant_id':'docs','promotion_number':1})
                task=api(setup.base,'/1/indexes/docs/batch','POST',{'requests':[{'action':'addObject','body':{'objectID':'one','marker':'saved'}}]})
                deadline=time.monotonic()+10
                while api(setup.base,f"/1/indexes/docs/task/{task['taskID']}")['status']!='published':
                    self.assertLess(time.monotonic(),deadline,'snapshot seed task did not publish')
                    time.sleep(.02)
            finally:setup.close()
            engine=Engine(binary,root/'data',env)
            try:
                api(engine.base,'/internal/ha/promote','POST',{'tenant_id':'docs','promotion_number':2})
                proxy.mode='snapshot_delay'
                started=time.monotonic()
                snapshot=api(engine.base,'/1/indexes/docs/snapshot','POST',{})
                self.assertGreater(time.monotonic()-started,1.1)
                self.assertGreater(snapshot['write_quiesce_ms'],0)
                self.assertLessEqual(snapshot['write_quiesce_ms'],2000)
                self.assertGreaterEqual(snapshot['contents_seq'],snapshot['source_seq'])
                uploads=[c.kwargs for c in store.client.put_object.call_args_list if c.kwargs['Key'].endswith('.tar.gz')]
                self.assertEqual(len(uploads),1)
                self.assertEqual(uploads[0]['IfNoneMatch'],'*')
                self.assertEqual(uploads[0]['ContentType'],'application/gzip')
                engine.process.kill();engine.process.wait()
            finally:engine.close()
            proxy.mode='normal';proxy.data_root=root/'fresh'
            restored=Engine(Path(os.environ['HA_TEST_BINARY']).resolve(),root/'fresh',env)
            try:self.assertEqual(api(restored.base,'/1/indexes/docs/one')['marker'],'saved')
            finally:restored.close()

    def test_release_guard_and_safe_prefix(self):
        with patch("subprocess.check_output", return_value=json.dumps({"profile": "debug", "features": ["fault-injection"]})):
            with self.assertRaises(ValueError):
                binary_info(Path("unused"), require_release=True)
        for prefix in ["/escape", "escape/", "a/../escape", "a//b", "a?b"]:
            with self.assertRaises(ValueError):
                safe_prefix(prefix)

    def test_sdk_list_translation_is_scoped_paginated_and_xml_compatible(self):
        import botocore.session
        from botocore.stub import Stubber
        client = botocore.session.get_session().create_client("s3", region_name="us-east-1",
            aws_access_key_id="local-test", aws_secret_access_key="local-secret", endpoint_url="http://127.0.0.1:9")
        store = S3Store.__new__(S3Store)
        store.client, store.bucket, store.run_prefix = client, "test-bucket", "ha/run"
        prefix = "ha/run/case/snapshots/id/"
        try:
            with Stubber(client) as stub, patch("socket.socket.connect", side_effect=AssertionError("network forbidden")):
                stub.add_response("list_objects_v2", {"IsTruncated": True, "NextContinuationToken": "page-2",
                    "Contents": [{"Key": prefix + "snapshot.tar.gz.json", "Size": 100, "LastModified": datetime(2026, 11, 27, tzinfo=timezone.utc)}]},
                    {"Bucket": "test-bucket", "Prefix": prefix})
                stub.add_response("list_objects_v2", {"IsTruncated": False, "Contents": []},
                    {"Bucket": "test-bucket", "Prefix": prefix, "ContinuationToken": "page-2"})
                status, xml, _ = store.request("/test-bucket/?list-type=2&prefix=" + prefix)
                self.assertEqual(status, 200)
                root = ET.fromstring(xml)
                self.assertEqual(root.find("{*}NextContinuationToken").text, "page-2")
                self.assertEqual(root.find("{*}Contents/{*}Key").text, prefix + "snapshot.tar.gz.json")
                _, xml, _ = store.request("/test-bucket/?list-type=2&prefix=" + prefix + "&continuation-token=page-2")
                self.assertEqual(ET.fromstring(xml).find("{*}IsTruncated").text, "false")
                with self.assertRaises(ValueError):
                    store.request("/test-bucket/?list-type=2&prefix=other-customer/")
                stub.assert_no_pending_responses()
        finally:
            client.close()

    @unittest.skipUnless(os.environ.get("HA_TEST_BINARY"), "set HA_TEST_BINARY for native SDK-proxy startup coverage")
    def test_sdk_list_xml_is_accepted_by_native_engine_startup(self):
        import botocore.session
        from botocore.stub import Stubber
        from http_proof import Proxy
        from step1_probe import Engine
        client = botocore.session.get_session().create_client("s3", region_name="us-east-1",
            aws_access_key_id="local-test", aws_secret_access_key="local-secret", endpoint_url="http://127.0.0.1:9")
        store = S3Store.__new__(S3Store)
        store.client, store.bucket, store.region, store.run_prefix = client, "test-bucket", "us-east-1", "ha/run"
        proxy, engine = None, None
        try:
            work = Path("target/ha-offline-work").resolve()
            work.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(dir=work) as tmp, Stubber(client) as stub:
                stub.add_response("list_objects_v2", {"IsTruncated": False, "Contents": []},
                    {"Bucket": "test-bucket", "Prefix": "ha/run/case/snapshots/unique-docs/", "MaxKeys":1000})
                for iteration in range(2):
                    stub.add_client_error("get_object", "NoSuchKey", http_status_code=404,
                        expected_params={"Bucket": "test-bucket", "Key": "ha/run/case/log/unique-docs/00000000000000000001"})
                    for prefix in ("snapshots/unique-docs/","log/unique-docs/"):
                        expected = {"Bucket": "test-bucket", "Prefix": "ha/run/case/"+prefix, "MaxKeys":1000}
                        if prefix.startswith("log/"):
                            # The bounded gap check starts strictly after the
                            # current slot, including the initial zero cursor.
                            expected["StartAfter"] = "ha/run/case/log/unique-docs/00000000000000000000"
                        stub.add_response("list_objects_v2", {"IsTruncated": False, "Contents": []}, expected)
                proxy = Proxy(store)
                proxy.data_root = Path(tmp) / "data"
                engine = Engine(Path(os.environ["HA_TEST_BINARY"]).resolve(), proxy.data_root,
                    {**store.env(proxy), "FLAPJACK_S3_BUCKET": store.bucket, "FLAPJACK_S3_REGION": store.region,
                     "FLAPJACK_HA_S3_LOG": "1", "FLAPJACK_HA_S3_PREFIX": "ha/run/case",
                     "FLAPJACK_HA_INDEX_IDENTITIES": '{"docs":"unique-docs"}', "FLAPJACK_SNAPSHOT_INTERVAL": "0"})
                stub.assert_no_pending_responses()
                engine.close()
                engine = None
        finally:
            if engine:
                engine.close()
            if proxy:
                proxy.close()
            client.close()


class RequestHookIsolationTests(unittest.TestCase):
    def test_safety_stop_keeps_the_fault_hook_and_resources_preserved(self):
        import io
        import tempfile
        from unittest.mock import Mock
        from http_proof import Proof
        store = Mock()
        store.case.return_value = ('local-bucket', 'local-prefix')
        fault = Mock(name='preserved-fault')
        def hold(case):
            case.store.request = fault
        with tempfile.TemporaryDirectory() as folder:
            cases = type('PreservedHookCase', (Proof,), {
                'store': store, 'output': Path(folder) / 'output',
                'work_dir': Path(folder) / 'work', 'safety_stop': {'synthetic': True},
                'test_hold': hold})
            result = unittest.TextTestRunner(stream=io.StringIO()).run(cases('test_hold'))
            self.assertTrue(result.wasSuccessful())
            self.assertIs(store.request, fault)

    def test_failed_case_restores_store_request_before_the_next_case(self):
        import io
        import tempfile
        from unittest.mock import Mock
        from http_proof import Proof

        original = Mock(name='original-request')
        store = Mock()
        store.case.return_value = ('local-bucket', 'local-prefix')
        store.request = original

        def mutate_and_fail(case):
            case.store.request = Mock(name='one-case-fault')
            case.fail('deliberate fixture failure')

        def check_next_case(case):
            case.assertIs(case.store.request, original)

        with tempfile.TemporaryDirectory() as folder:
            cases = type('HookCases', (Proof,), {
                'store': store, 'output': Path(folder) / 'output',
                'work_dir': Path(folder) / 'work',
                'test_mutate': mutate_and_fail, 'test_next': check_next_case})
            output = io.StringIO()
            result = unittest.TextTestRunner(stream=output).run(unittest.TestSuite([
                cases('test_mutate'), cases('test_next')]))
            self.assertEqual(len(result.errors), 0, output.getvalue())
            self.assertEqual(len(result.failures), 1, output.getvalue())
            self.assertIn('deliberate fixture failure', result.failures[0][1])


if __name__ == "__main__":
    unittest.main(verbosity=2)
