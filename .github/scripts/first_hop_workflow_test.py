"""Execute the first-hop command and its real candidate aggregate decision."""
import importlib.util
import json
import os
import re
from pathlib import Path
import subprocess
import shutil
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('tiers', ROOT / 'engine/tests/test_ci_test_tiers.py')
tiers = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tiers)


def jobs():
    return tiers._jobs_from_workflow((ROOT / '.github/workflows/ci.yml').read_text())


def proof():
    return action_steps((ROOT/'.github/actions/fenced-first-hop/action.yml').read_text())


def action_steps(text):
    steps=text.split('  steps:\n',1)[1]
    return '    steps:\n'+'\n'.join('  '+line for line in steps.splitlines())


def require_wiring(ci, private, release, action):
    public_jobs,private_jobs,release_jobs=[tiers._jobs_from_workflow(text)for text in (ci,private,release)]
    for job in (public_jobs['fenced-first-hop'],private_jobs['fenced-first-hop'],release_jobs['fenced_release_first_hop']):
        assert not re.search(r'(?m)^    (?:continue-on-error|if):\s*(?:true|false)\s*$',job)
        assert not re.search(r'(?m)^    continue-on-error:',job)
        calls=[step for step in re.split(r'(?m)^      - ',job)[1:]if 'uses: ./.github/actions/fenced-first-hop' in step]
        assert len(calls)==1
        assert not re.search(r'(?m)^        (?:if|continue-on-error):',calls[0])
    assert 'fenced-first-hop' in tiers._job_needs(private_jobs['check'])
    assert "github.event_name != 'merge_group'" not in private_jobs['ha-build']
    for name in ('release', 'docker_prepare'):
        consumer=release_jobs[name]
        assert 'fenced_release_first_hop' in tiers._job_needs(consumer)
        # Keep GitHub's default success() gate. An always() consumer can ignore
        # failed or skipped prerequisites even when its needs edge is present.
        assert not re.search(r'(?m)^    if:',consumer)
    released=release_jobs['fenced_release_first_hop']
    assert 'name: flapjack-x86_64-unknown-linux-musl' in released
    assert released.index('prepare_first_hop_release.py')<released.index('./.github/actions/fenced-first-hop')
    owner=action_steps(action)
    for step in re.split(r'(?m)^      - ',owner)[1:]:
        assert not re.search(r'(?m)^        continue-on-error:',step)
        if 'actions/upload-artifact@' in step:assert '\n        if: always()\n' in step
        else:assert not re.search(r'(?m)^        if:',step)
    pinned=run_block(owner,'Verify the published predecessor before execution')
    verifier='env -u GH_TOKEN -u GITHUB_TOKEN python3 .github/scripts/verify_first_hop_predecessor.py "$RUNNER_TEMP/published36" "$RUNNER_TEMP/published36-runtime" > "$RUNNER_TEMP/first-hop-published-identity.json"'
    lines=[line for line in pinned.splitlines()if 'verify_first_hop_predecessor.py' in line]
    assert lines==[verifier], 'the verifier must be a standalone, fail-closed command'
    assert 'set -euo pipefail' in pinned.splitlines()
    assert not re.search(r'(^|[;\n])\s*set\s+[^;\n]*\+', pinned), 'predecessor verifier must not disable shell options'
    run=run_block(owner,'Run all first-hop cases')
    assert '--fence-first-hop' in run and 'check_first_hop_results.py' in run


def run_block(job, title):
    step = job.split('      - name: ' + title + '\n', 1)[1]
    block = step.split('\n      - ', 1)[0]
    script = block.split('        run: |\n', 1)[1]
    return '\n'.join(line[10:] for line in script.splitlines())


class FirstHopWorkflow(unittest.TestCase):
    def test_every_proof_caller_and_shared_step_is_unconditional_and_non_optional(self):
        texts=[(ROOT/path).read_text()for path in ('.github/workflows/ci.yml','.github/workflows/private-ci.yml',
            '.github/workflows/release.yml','.github/actions/fenced-first-hop/action.yml')]
        require_wiring(*texts)
        for location,before,after in [(3,'python3 .github/scripts/verify_first_hop_predecessor.py','tar xzf'),
            (3,'    - name: Run all first-hop cases\n','    - name: Run all first-hop cases\n      if: false\n'),
            (3,'    - name: Run all first-hop cases\n','    - name: Run all first-hop cases\n      continue-on-error: true\n'),
            (0,'  fenced-first-hop:\n','  fenced-first-hop:\n    continue-on-error: true\n'),
            (2,'  fenced_release_first_hop:\n','  fenced_release_first_hop:\n    if: false\n')]:
            with self.subTest(location=location,after=after):
                changed=list(texts);self.assertIn(before,changed[location]);changed[location]=changed[location].replace(before,after,1)
                with self.assertRaises(AssertionError):require_wiring(*changed)

    def test_release_consumers_cannot_publish_past_failed_hop(self):
        texts=[(ROOT/path).read_text()for path in ('.github/workflows/ci.yml','.github/workflows/private-ci.yml',
            '.github/workflows/release.yml','.github/actions/fenced-first-hop/action.yml')]
        require_wiring(*texts)
        for job in ('release', 'docker_prepare'):
            for condition in ('always()', "always() && needs.build.result == 'success'",
                              "always() && needs.fenced_release_first_hop.result == 'success' || true"):
                with self.subTest(job=job, condition=condition):
                    changed=list(texts)
                    before=f'  {job}:\n'
                    self.assertIn(before,changed[2])
                    changed[2]=changed[2].replace(before,before+f'    if: {condition}\n',1)
                    with self.assertRaises(AssertionError):require_wiring(*changed)

    def test_docker_candidate_dependency_cannot_drop_the_hop(self):
        texts=[(ROOT/path).read_text()for path in ('.github/workflows/ci.yml','.github/workflows/private-ci.yml',
            '.github/workflows/release.yml','.github/actions/fenced-first-hop/action.yml')]
        changed=list(texts)
        job=tiers._jobs_from_workflow(changed[2])['docker_prepare']
        self.assertIn(', fenced_release_first_hop]',job)
        changed[2]=changed[2].replace(job,job.replace(', fenced_release_first_hop]',']',1),1)
        with self.assertRaises(AssertionError):require_wiring(*changed)

    def test_predecessor_verifier_cannot_swallow_failure(self):
        texts=[(ROOT/path).read_text()for path in ('.github/workflows/ci.yml','.github/workflows/private-ci.yml',
            '.github/workflows/release.yml','.github/actions/fenced-first-hop/action.yml')]
        for suffix in (' || true', '; true', ' | cat'):
            with self.subTest(suffix=suffix):
                changed=list(texts)
                line=next(line for line in changed[3].splitlines()if 'env -u GH_TOKEN -u GITHUB_TOKEN python3 .github/scripts/verify_first_hop_predecessor.py ' in line)
                changed[3]=changed[3].replace(line,line+suffix,1)
                with self.assertRaises(AssertionError):require_wiring(*changed)


    def test_predecessor_verifier_cannot_disable_shell_options(self):
        texts=[(ROOT/path).read_text()for path in ('.github/workflows/ci.yml','.github/workflows/private-ci.yml',
            '.github/workflows/release.yml','.github/actions/fenced-first-hop/action.yml')]
        for option in ('+e', '+o errexit', '+u', '-e +o errexit', '-u +e'):
            with self.subTest(option=option):
                changed=list(texts)
                line=next(line for line in changed[3].splitlines()if 'env -u GH_TOKEN -u GITHUB_TOKEN python3 .github/scripts/verify_first_hop_predecessor.py ' in line)
                changed[3]=changed[3].replace(line,'        set '+option+'\n'+line+'\n        true',1)
                with self.assertRaisesRegex(AssertionError, 'disable shell options'):
                    require_wiring(*changed)

    def test_gate_prints_every_artifact_without_a_fenced_proof(self):
        owner = proof()
        self.assertIn('Report fenced proof coverage', owner)
        script = run_block(owner, 'Report fenced proof coverage')
        result = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], cwd=ROOT,
            env=dict(os.environ, GITHUB_WORKSPACE=str(ROOT)), capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        readme = (ROOT / '.github/workflows/README.md').read_text()
        release = (ROOT / '.github/workflows/release.yml').read_text()
        targets = set(re.findall(r'(?m)^\s*- target: ([a-z0-9_-]+)\s*$', release))
        self.assertTrue(targets)
        artifacts = {f"flapjack-{target}.{'zip' if 'windows' in target else 'tar.gz'}"
                     for target in targets if target != 'x86_64-unknown-linux-musl'}
        platforms = set(re.findall(r'(?m)^\s*platforms: (linux/[^\s]+)\s*$', release))
        self.assertTrue(platforms)
        for artifact in artifacts | platforms:
            self.assertIn(artifact, result.stdout)
            self.assertIn(artifact, readme)

    def test_new_release_target_is_reported_without_editing_a_second_list(self):
        script = run_block(proof(), 'Report fenced proof coverage')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            shutil.copytree(ROOT / '.github', root / '.github')
            release = root / '.github/workflows/release.yml'
            text = release.read_text()
            before = '          - target: aarch64-unknown-linux-musl\n'
            self.assertIn(before, text)
            release.write_text(text.replace(before,
                '          - target: aarch64-unknown-freebsd\n            os: ubuntu-latest\n' + before, 1))
            result = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], cwd=root,
                env=dict(os.environ, GITHUB_WORKSPACE=str(root)), capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('flapjack-aarch64-unknown-freebsd.tar.gz', result.stdout)

    def test_real_predecessor_verifier_failure_stops_the_step(self):
        script=run_block(proof(),'Verify the published predecessor before execution')
        with tempfile.TemporaryDirectory()as directory:
            root=Path(directory)
            verifier=root/'.github/scripts/verify_first_hop_predecessor.py'
            verifier.parent.mkdir(parents=True)
            verifier.write_text('raise SystemExit(17)\n')
            tools=root/'tools';tools.mkdir()
            gh=tools/'gh';gh.write_text('#!/bin/sh\nexit 0\n');gh.chmod(0o755)
            result=subprocess.run(['bash','-euo','pipefail','-c',script],cwd=root,
                env=dict(os.environ,RUNNER_TEMP=str(root),PATH=str(tools)+os.pathsep+os.environ['PATH']),
                capture_output=True,text=True)
            self.assertEqual(result.returncode,17,result.stdout+result.stderr)

    def test_candidate_aggregate_refuses_first_hop_failure_cancel_or_skip(self):
        gate = jobs()['public-candidate-gate']
        names = tiers._job_needs(gate)
        script = run_block(gate, 'Require the trusted repository, branch, and every expected job')
        env = dict(os.environ, ACTUAL_REPOSITORY='flapjackhq/flapjack',
                   ACTUAL_EVENT='push', ACTUAL_REF='refs/heads/public-candidate/fixture',
                   PRIVATE_MAIN='false', RUST_NEEDED='true')
        for state in ('success', 'failure', 'cancelled', 'skipped'):
            with self.subTest(state=state):
                results = {name: {'result': state if name == 'fenced-first-hop' else 'success'} for name in names}
                result = subprocess.run(['bash', '-euo', 'pipefail', '-c', script],
                                        env=dict(env, NEEDS_JSON=json.dumps(results)), capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, state == 'success', result.stdout + result.stderr)

    def test_real_step_runs_once_preserves_failure_and_removes_github_credentials(self):
        script = run_block(proof(), 'Run all first-hop cases')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / 'engine/tests/ha_slice1'
            path.mkdir(parents=True)
            probe = path / 'run.py'
            probe.write_text('''import json,os,sys
from pathlib import Path
p=Path(os.environ['RUNNER_TEMP'])/'calls.jsonl'
with p.open('a') as stream:stream.write(json.dumps({'args':sys.argv[1:],'tokens':[key for key in ('GH_TOKEN','GITHUB_TOKEN') if key in os.environ]})+'\\n')
output=Path(sys.argv[sys.argv.index('--output')+1]);output.mkdir(exist_ok=True)
for name in ('acknowledged-prefix','unconfirmed-suffix','new-follower-planned','new-follower-crash'):(output/(name+'.json')).write_text(json.dumps({'passed':True,'phase':'complete'}))
sys.exit(int(os.environ['FIXTURE_EXIT']))
''')
            checker=root/'.github/scripts/check_first_hop_results.py';checker.parent.mkdir(parents=True)
            shutil.copy2(ROOT/'.github/scripts/check_first_hop_results.py',checker)
            env = dict(os.environ, RUNNER_TEMP=str(root), GH_TOKEN='fixture',
                       GITHUB_TOKEN='fixture', FIXTURE_EXIT='0',GITHUB_WORKSPACE=str(root))
            for status in (0, 17):
                env['FIXTURE_EXIT'] = str(status)
                # Each invocation uses a fresh work/output location, exactly as a hosted job does.
                if (root / 'first-hop-work').exists():
                    (root / 'first-hop-work').rmdir()
                result = subprocess.run(['bash', '-euo', 'pipefail', '-c', script], cwd=root/'engine',
                                        env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, status, result.stderr)
            calls = [json.loads(line) for line in (root/'calls.jsonl').read_text().splitlines()]
            self.assertEqual(len(calls), 2)
            for call in calls:
                self.assertEqual(call['tokens'], [])
                self.assertEqual(call['args'], [str(root/'first-hop-candidate/flapjack'),
                    '--predecessor', str(root/'published36-runtime/flapjack'), '--fence-first-hop',
                    '--output', str(root/'first-hop-proof'), '--work-dir', str(root/'first-hop-work')])

    def test_harness_zero_without_all_passed_results_cannot_pass(self):
        script=run_block(proof(),'Run all first-hop cases')
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);probe=root/'engine/tests/ha_slice1/run.py';probe.parent.mkdir(parents=True)
            probe.write_text('raise SystemExit(0)\n')
            checker=root/'.github/scripts/check_first_hop_results.py';checker.parent.mkdir(parents=True)
            shutil.copy2(ROOT/'.github/scripts/check_first_hop_results.py',checker)
            result=subprocess.run(['bash','-euo','pipefail','-c',script],cwd=root/'engine',
                env=dict(os.environ,RUNNER_TEMP=str(root),GITHUB_WORKSPACE=str(root)),capture_output=True,text=True)
            self.assertNotEqual(result.returncode,0,'zero exit without either case JSON was accepted')

    def test_both_case_files_must_be_complete_and_boolean_passed(self):
        spec=importlib.util.spec_from_file_location('results',ROOT/'.github/scripts/check_first_hop_results.py')
        module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
        for case,bad in ((case,bad) for case in ('acknowledged-prefix','unconfirmed-suffix','new-follower-planned','new-follower-crash')
                         for bad in ('missing',False,1,'true','incomplete')):
            with self.subTest(case=case,bad=bad),tempfile.TemporaryDirectory()as directory:
                root=Path(directory)
                for name in ('acknowledged-prefix','unconfirmed-suffix','new-follower-planned','new-follower-crash'):
                    if name==case and bad=='missing':continue
                    value={'passed':True,'phase':'complete'}
                    if name==case:
                        if bad=='incomplete':value['phase']='settling'
                        else:value['passed']=bad
                    (root/(name+'.json')).write_text(json.dumps(value))
                with self.assertRaises(ValueError):module.verify(root)

    def test_original_receipts_cannot_omit_new_follower_takeovers(self):
        spec = importlib.util.spec_from_file_location('results', ROOT / '.github/scripts/check_first_hop_results.py')
        module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in ('acknowledged-prefix', 'unconfirmed-suffix'):
                (root / (name + '.json')).write_text(json.dumps({'passed': True, 'phase': 'complete'}))
            with self.assertRaisesRegex(ValueError, 'new-follower'):
                module.verify(root)

    def test_release_archive_is_checked_before_execution(self):
        import first_hop_predecessor_test as fixtures
        import prepare_first_hop_release as candidate
        for fault in ('none','source','profile','build-target','artifact-target','archive','binary'):
            with self.subTest(fault=fault),tempfile.TemporaryDirectory()as directory:
                root=Path(directory);marker,archive,manifest,expected=fixtures.PublishedFirstHop().fixture(root)
                data=json.loads(manifest.read_text())
                if fault=='source':data['build']['revision']='0'*40
                if fault=='profile':data['build']['profile']='debug'
                if fault=='binary':data['artifact']['binarySha256']='0'*64
                if fault=='build-target':data['build']['target']='aarch64-unknown-linux-musl'
                if fault=='artifact-target':data['artifact']['target']='aarch64-unknown-linux-musl'
                manifest.write_text(json.dumps(data))
                if fault=='archive':archive.write_bytes(archive.read_bytes()+b'changed')
                if fault=='none':
                    result=candidate.prepare(root,root/'runtime',expected['revision'])
                    self.assertTrue(marker.exists());self.assertEqual(result['archiveSha256'],expected['archive_sha256'])
                else:
                    with self.assertRaises(ValueError):candidate.prepare(root,root/'runtime',expected['revision'])
                    self.assertFalse(marker.exists())


class ReleasedRetirement(unittest.TestCase):
    def test_only_one_confirmed_36_held_queue_failure_gets_a_followup(self):
        import sys
        from types import SimpleNamespace
        from unittest.mock import patch
        sys.path.insert(0, str(ROOT / 'engine/tests/ha_slice1'))
        import first_hop
        cause = ('S3 error: HA log: Tantivy error: destination write queue drain failed for docs: '
                 'S3 error: HA log: HA pipeline generation is held: '
                 'writer superseded by a confirmed takeover; rebuild on restart')
        for case in ('allowed', 'occupied_takeover', 'first200', 'first200_7s', 'first200_50s', 'wrong_cause', 'wrong_version', 'wrong_revision', 'wrong_profile', 'bad_body', 'second503', 'second500',
                     'first500', 'old_log', 'writable', 'crash'):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as directory:
                log = Path(directory) / 'old.log'; log.write_text('')
                body = {'tenant_id': 'docs', 'identity': 'released', 'retire': True}
                build = {'version': '1.0.36', 'profile': 'release', 'revision': 'fab7c36d041e137114d58535d8a7695b05ae8773'}
                if case == 'wrong_version': build['version'] = '1.0.41'
                if case == 'wrong_revision': build['revision'] = '0' * 40
                if case == 'wrong_profile': build['profile'] = 'debug'
                warning = ' WARN HA local removal is not settled tenant="docs" error=' + cause + '\n'
                if case == 'occupied_takeover':
                    warning = warning.replace('writer superseded by a confirmed takeover; rebuild on restart',
                                              'S3 error: HA log: slot occupied by takeover or different batch; stopping')
                if case == 'old_log': log.write_text(warning)
                calls = []
                elapsed = [0]
                def attempt(url, method, actual, timeout=60):
                    calls.append((url, method, actual.copy()))
                    if len(calls) == 1:
                        if case in ('first200', 'first200_7s', 'first200_50s'):
                            delay = {'first200': 0, 'first200_7s': 7, 'first200_50s': 50}[case]
                            if delay > timeout: raise TimeoutError('healthy DELETE exceeded request timeout')
                            elapsed[0] += delay
                            return 200, b'{"tenant_id":"docs","status":"removed"}', {}
                        if case != 'old_log':
                            with log.open('a') as stream:
                                stream.write(warning if case != 'wrong_cause' else ' WARN remote upload outcome is uncertain\n')
                        if case == 'bad_body': return 503, b'{"message":"Mutations are fenced","status":503}', {}
                        code = 500 if case == 'first500' else 503
                        return code, json.dumps({'message': 'Retirement is held; an earlier remote upload cannot be proven finished', 'status': code}).encode(), {}
                    code = {'second503': 503, 'second500': 500}.get(case, 200)
                    return code, json.dumps({'tenant_id': 'docs', 'status': 'removed'}).encode(), {}
                engine = SimpleNamespace(base='http://old', log=SimpleNamespace(name=str(log)))
                with patch.object(first_hop, 'request', side_effect=attempt), patch.object(first_hop, 'api', return_value={'identity': 'released', 'writable': case == 'writable'}), \
                     patch.object(first_hop.time, 'monotonic', side_effect=lambda: elapsed[0]):
                    if case in ('allowed', 'occupied_takeover', 'first200', 'first200_7s', 'first200_50s'):
                        first_hop.retire_old_copy(engine, build, body, {}, True)
                    else:
                        with self.assertRaises(AssertionError):
                            first_hop.retire_old_copy(engine, build, body, {}, case != 'crash')
                self.assertEqual(len(calls), 2 if case in ('allowed', 'occupied_takeover', 'second503', 'second500') else 1)
                self.assertTrue(all(call == ('http://old/internal/ha/indexes', 'DELETE', body) for call in calls))

    def test_new_follower_requires_old_copy_search_refusal(self):
        import copy
        import sys
        from types import SimpleNamespace
        from unittest.mock import patch
        sys.path.insert(0, str(ROOT / 'engine/tests/ha_slice1'))
        import first_hop
        for fault in (None, 'search_answers'):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                output = root / 'output'; output.mkdir()
                sequence, deletes = [0], [0]
                removed = [False]
                data = {'old': {'documents': {}, 'settings': {}, 'rules': {}, 'synonyms': {}}}
                proxy = SimpleNamespace(snapshot_requests=[], close=lambda: None)
                build = {'version': '1.0.36', 'profile': 'release',
                         'revision': 'fab7c36d041e137114d58535d8a7695b05ae8773'}
                leader = {'identity': 'released', 'state': 'writer', 'writable': True, 'held': None,
                          'promotion_number': 2, 'writer_id': 'new', 'own_writer_id': 'new'}
                old_log = [None]

                class Engine:
                    def __init__(self, binary, folder, environment, startup_timeout):
                        self.base = 'http://' + folder.name
                        self.folder = folder
                        folder.mkdir(exist_ok=True)
                        (folder / 'docs').mkdir(exist_ok=True)
                        self.log = SimpleNamespace(name=str(folder.parent / (folder.name + '.log')))
                        Path(self.log.name).touch()
                        self.process = SimpleNamespace(returncode=None)
                        self.process.poll = lambda: self.process.returncode
                        if folder.name == 'old': old_log[0] = Path(self.log.name)
                        if folder.name == 'candidate' and 'candidate' not in data:
                            data['candidate'] = copy.deepcopy(data['old'])
                            proxy.snapshot_requests.append({'method': 'GET', 'status': 200,
                                                            'path': '/snapshot', 'response_bytes': 1})

                    def close(self):
                        pass

                def stop(engine):
                    engine.process.returncode = 0

                def view(engine):
                    value = copy.deepcopy(data[engine.folder.name])
                    for key in ('rules', 'synonyms'): value[key] = list(value[key].values())
                    return value

                def pair(old, new):
                    data['candidate'] = copy.deepcopy(data['old'])
                    state = {'source_seq': sequence[0], 'promotion_number': 1, 'writer_id': 'old'}
                    return [state.copy(), state.copy()]

                def api(base, path, method='GET', body=None):
                    name = base.removeprefix('http://')
                    if path == '/internal/build-info': return build.copy()
                    if path == '/internal/ha/promote':
                        data['candidate'] = copy.deepcopy(data['old'])
                        return leader.copy()
                    if path.startswith('/internal/ha/status'):
                        if name == 'candidate': return leader.copy()
                        return {'identity': 'released', 'state': 'needs_rebuild', 'writable': False}
                    value = data[name]
                    suffix = path.removeprefix('/1/indexes/docs/')
                    if suffix == 'query':
                        rows = list(value['documents'].values())
                        counts = {}
                        for row in rows: counts[row['group']] = counts.get(row['group'], 0) + 1
                        return {'hits': rows, 'nbHits': len(rows), 'facets': {'group': counts},
                                'exhaustiveNbHits': True, 'exhaustiveFacetsCount': True}
                    if suffix == 'batch':
                        for row in body['requests']:
                            value['documents'][row['body']['objectID']] = copy.deepcopy(row['body'])
                    elif suffix.endswith('/partial'):
                        value['documents'][suffix.split('/')[0]]['counter'] += body['counter']['value']
                    elif suffix == 'settings': value['settings'].update(body)
                    else:
                        kind, identity = suffix.split('/')
                        value[kind][identity] = copy.deepcopy(body)
                    sequence[0] += 1
                    return {'taskID': sequence[0]}

                def request(url, method='GET', body=None):
                    if url.endswith('/snapshot'): return 200, b'{"key":"snapshot"}', {}
                    if url.endswith('/batch'): return 503, b'{}', {}
                    if url.endswith('/query'):
                        return 200 if fault == 'search_answers' else 503, b'{}', {}
                    if method == 'DELETE':
                        deletes[0] += 1
                        if deletes[0] == 1:
                            with old_log[0].open('a') as stream:
                                stream.write(' WARN HA local removal is not settled error=S3 error: HA log: '
                                             'Tantivy error: destination write queue drain failed for docs: '
                                             'S3 error: HA log: HA pipeline generation is held: '
                                             'writer superseded by a confirmed takeover; rebuild on restart\n')
                            return 503, json.dumps({'message': 'Retirement is held; an earlier remote upload cannot be proven finished', 'status': 503}).encode(), {}
                        removed[0] = True
                        next(root.glob('new-follower-planned-*/old/docs')).rmdir()
                        return 200, b'{"tenant_id":"docs","status":"removed"}', {}
                    self.assertTrue(url.endswith('/internal/ha/status?tenant_id=docs'), url)
                    self.assertTrue(removed[0])
                    return 404, b'{}', {}

                store = SimpleNamespace(case=lambda label: ('bucket', 'prefix'),
                                        env=lambda proxy: {}, region='local')
                with patch.multiple(first_hop, Engine=Engine, Proxy=lambda store: proxy,
                                    api=api, request=request, pair=pair, view=view,
                                    ensure_writer=lambda engine: None, published=lambda *args: None,
                                    stop_gracefully=stop):
                    if fault is None:
                        result = first_hop.run_new_follower('old', 'new', store, output, root, False)
                        self.assertTrue(result['passed'])
                        self.assertTrue(result['old_retired'])
                        self.assertEqual(result['records'], 11)
                    else:
                        with self.assertRaisesRegex(AssertionError, 'fenced old copy answered a search'):
                            first_hop.run_new_follower('old', 'new', store, output, root, False)


if __name__ == '__main__':
    unittest.main()
