"""Execute the actual workflow command against a controlled libtest fixture."""
import hashlib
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

ROOT = Path(__file__).resolve().parents[2]


class CandidateGroups(unittest.TestCase):
    def run_workflow(self, workflow, failing=False, journal_failure=False, force_shards=False, empty_ordinary=False, contract_failure=False, ambiguous_contract=False, transport_warning=False, main_halves=False, added_test=None, weighted_ordinary=False, half_env=False):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / "executed.jsonl"
            binary = root / "candidate-core/core-tests"
            binary.parent.mkdir()
            binary.write_text("#!" + sys.executable + "\n" + r'''
import json, os, sys
names = ['ordinary::one', 'ordinary::two', 'ordinary::one::child', 'query::executor::bounded_tests::held_queries', 'index::ha_log::tests::failed_journal_persistence_prevents_every_put', 'query::executor::metrics_tests::cold_budget', 'query::executor::metrics_tests::field_budget', 'index::manager::tests::writer_slot_timeout_tests::writes_are_refused_after_one_client_wait_while_every_slot_stays_busy']
if os.environ.get('WEIGHTED_ORDINARY') == '1': names += ['index::manager::ranking::route_matrix_tests::route_matrix', 'index::manager::ranking::tagged_words_tests::several_word_shapes_match_todays_path']
if os.environ.get('ADDED_TEST'): names.append(os.environ['ADDED_TEST'])
if os.environ.get('AMBIGUOUS_CONTRACT') == '1': names.append('other::writes_are_refused_after_one_client_wait_while_every_slot_stays_busy')
if os.environ.get('EMPTY_ORDINARY') == '1': names = [n for n in names if not n.startswith('ordinary::')]
args = sys.argv[1:]
if '--list' in args:
    print(''.join(name + ': test\n' for name in names), end='')
    sys.exit(0)
skips = [args[i+1] for i,x in enumerate(args) if x == '--skip']
filters = [x for i,x in enumerate(args) if not x.startswith('-') and (i == 0 or args[i-1] != '--skip')]
selected = [n for n in names if not any(s in n for s in skips) and (not filters or any((f == n if '--exact' in args else f in n) for f in filters))]
contract = [n for n in selected if n.endswith('writes_are_refused_after_one_client_wait_while_every_slot_stays_busy')]
timing = [n for n in selected if 'metrics_tests::' in n]
bounded = [n for n in selected if 'bounded_tests::' in n]
journal = [n for n in selected if n.endswith('failed_journal_persistence_prevents_every_put')]
ordinary = [n for n in selected if n not in timing and n not in journal and n not in bounded and n not in contract]
if contract and (ordinary or timing or journal or bounded or '--test-threads=1' not in args or '--exact' not in args):
    print('real slot-refusal deadline shared its scheduler', file=sys.stderr)
    sys.exit(26)
if bounded and (ordinary or timing or journal or '--test-threads=1' not in args):
    print('bounded pool shared process-global admission with other searches', file=sys.stderr)
    sys.exit(25)
if journal and (ordinary or timing or '--test-threads=1' not in args or '--exact' not in args):
    print('journal deadline shared its scheduler', file=sys.stderr)
    sys.exit(24)
# This controlled fixture exposes the overlap instead of relying on scheduler jitter.
if timing and (ordinary or '--test-threads=1' not in args):
    print('timing case shared its scheduler', file=sys.stderr)
    sys.exit(23)
with open(os.environ['CASE_LOG'], 'a') as output:
    for n in selected: output.write(json.dumps(n)+'\n')
if journal and os.environ.get('FAIL_JOURNAL') == '1':
    if '--nocapture' in args: print('retained journal assertion', flush=True)
    sys.exit(17)
if contract and os.environ.get('FAIL_CONTRACT') == '1': sys.exit(19)
if ordinary and os.environ.get('EMIT_TRANSPORT_WARNING') == '1':
    print('HA_LOG_TRANSPORT '+json.dumps({'operation':'LIST','index_identity':'concurrent-history-fixture','attempt':1,'delay_ms':50,'retrying':True,'error':'HA log: LIST: error sending request; source: connection closed before message completed'}),file=sys.stderr,flush=True)
if ordinary and os.environ.get('FAIL_ORDINARY') == '1': sys.exit(7)
''')
            binary.chmod(0o700)
            text = (ROOT / '.github/workflows' / workflow).read_text()
            block = text.split('      - name: Candidate core tests\n', 1)[1].split('\n      - ', 1)[0].split('\n  clippy:', 1)[0]
            command = re.search(r'^        run: (.+)$', block, re.M).group(1)
            command = command.replace('${{ steps.candidate-build.outputs.executable }}', str(binary))
            env = {**os.environ, 'CASE_LOG': str(log), 'FAIL_ORDINARY': '1' if failing else '0', 'FAIL_JOURNAL': '1' if journal_failure else '0', 'RUNNER_TEMP': str(root), 'EMPTY_ORDINARY': '1' if empty_ordinary else '0', 'FAIL_CONTRACT':'1' if contract_failure else '0', 'AMBIGUOUS_CONTRACT':'1' if ambiguous_contract else '0', 'EMIT_TRANSPORT_WARNING':'1' if transport_warning else '0','GITHUB_STEP_SUMMARY':str(root/'summary.md'),'ADDED_TEST':added_test or '', 'WEIGHTED_ORDINARY':'1' if weighted_ordinary else '0'}
            if force_shards and '--shard' not in command:command += ' --shard "$CORE_SHARD"'
            shards = [1, 2] if '--shard' in command else [None]
            if '--shard' in command and '\n  core:\n' in text:
                core=text.split('\n  core:\n',1)[1].split('\n  clippy:',1)[0]
                shards=json.loads(re.search(r'^        shard: (\[.*\])$',core,re.M).group(1))
            outcomes=[]
            half_cases={}
            pairs=[(None,1),(None,2)] if main_halves else [(shard,0) for shard in shards]
            for shard,half in pairs:
                actual=command.replace('${{ matrix.shard }}',str(shard))
                if half_env is not False: actual=('unset CANDIDATE_MAIN_HALF; ' if half_env is None else 'export CANDIDATE_MAIN_HALF=; ')+actual
                before=len(log.read_text().splitlines()) if log.exists() else 0
                outcomes.append(subprocess.run(['bash','-c',actual],cwd=ROOT/'engine',env=dict(env,CORE_SHARD=str(shard),CANDIDATE_MAIN_HALF=str(half)),text=True,capture_output=True))
                half_cases[half]=[json.loads(line) for line in log.read_text().splitlines()[before:]] if log.exists() else []
            result=subprocess.CompletedProcess(command,next((r.returncode for r in outcomes if r.returncode),0),''.join(r.stdout for r in outcomes),''.join(r.stderr for r in outcomes))
            cases = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
            summary = root/'summary.md'
            result.half_exitcodes = {half:r.returncode for (_,half),r in zip(pairs,outcomes)}
            result.half_cases = half_cases
            result.step_summary = summary.read_text() if summary.exists() else ''
            return result, cases

    def test_main_halves_cover_the_old_inventory_and_future_module_tests_once(self):
        for added in ('index::manager::ranking::new_module::future_case',
                      'a_future_module::one::child',
                      'future::query::executor::metrics_tests::new_budget'):
            with self.subTest(added=added):
                old, expected = self.run_workflow('ci.yml', added_test=added, weighted_ordinary=True)
                result, actual = self.run_workflow('ci.yml', main_halves=True, added_test=added, weighted_ordinary=True)
                self.assertEqual(old.returncode, 0, old.stderr)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn('index::manager::ranking::tagged_words_tests::several_word_shapes_match_todays_path', result.half_cases[1])
                self.assertEqual(sorted(actual), sorted(expected))
                self.assertEqual(len(actual), len(set(actual)))
                self.assertIn(added, actual)
                self.assertFalse(set(result.half_cases[1]) & set(result.half_cases[2]))
                self.assertTrue(result.half_cases[2])

    def test_main_halves_keep_failures_and_isolated_groups(self):
        result, cases = self.run_workflow('ci.yml', main_halves=True,
                                          failing=True, journal_failure=True, weighted_ordinary=True)
        self.assertEqual(result.returncode, 17, result.stdout+result.stderr)
        self.assertEqual(result.half_exitcodes, {1:17, 2:7})
        self.assertEqual(len(cases), 10)
        self.assertEqual(len(set(cases)), 10)
        self.assertIn('retained journal assertion', result.stdout)

    def test_main_empty_half_is_a_named_failure_before_execution(self):
        for added in (None, 'future_module::singleton'):
            result,cases=self.run_workflow('ci.yml',main_halves=True,empty_ordinary=True,added_test=added)
            self.assertEqual(result.returncode,1,result.stdout+result.stderr)
            self.assertEqual(result.half_exitcodes,{1:1,2:0 if added else 1})
            for half,code in result.half_exitcodes.items():
                if code: self.assertIn(f'empty main half {half}/2',result.stderr)
            self.assertEqual(result.half_cases[1],[])
            self.assertEqual(cases,[added] if added else [])

    def test_weighted_halves_are_deterministic_and_cover_every_live_name(self):
        sys.path.insert(0, str(ROOT/'engine/tests'))
        from candidate_main_balance import WEIGHTS, balanced_halves
        from run_candidate_tests import run
        names = list(WEIGHTS) + [f'future_module::case_{i}' for i in range(300)]
        a, b = balanced_halves(names)
        self.assertCountEqual(a+b, names)
        self.assertFalse(set(a) & set(b))
        self.assertEqual([a,b], balanced_halves(list(reversed(names))))
        with self.assertRaisesRegex(ValueError, 'duplicate'):
            balanced_halves(['same', 'same'])
        for shard, half in [(None, '3'), (None, '-1'), (None, '01'), (None, 'bad'), (None, ' 1'), (1, '1')]:
            with patch.dict(os.environ, CANDIDATE_MAIN_HALF=half), self.assertRaisesRegex(ValueError, 'CANDIDATE_MAIN_HALF'):
                run('must-not-launch', shard)
        for value in (None, ''):
            result,cases=self.run_workflow('ci.yml',half_env=value)
            self.assertEqual((result.returncode,len(cases)),(0,8),result.stderr)

    def test_only_private_main_or_exact_private_dispatch_selects_two_halves(self):
        text=(ROOT/'.github/workflows/ci.yml').read_text()
        job=text.split('  rust-tests-fast:\n')[1].split('\n  rust-tests-all:')[0]
        condition=re.search(r'^    if: (.+)$',job,re.M)[1]
        match=re.search(r'^        half: \$\{\{ (.+) \}\}$',job,re.M)
        self.assertIsNotNone(match, 'private main requires the two-half matrix')
        matrix=match[1]
        for repo,event,private,trusted,source,expected in [
            ('gridl-dev/flapjack_dev','push',True,True,'a'*40,[1,2]),
            ('flapjackhq/flapjack','push',False,True,'a'*40,[0]),
            ('flapjackhq/flapjack','push',True,True,'a'*40,[0]),
            ('gridl-dev/flapjack_dev','push',False,False,'a'*40,None),
            ('gridl-dev/flapjack_dev','pull_request',False,False,'a'*40,None),
            ('gridl-dev/flapjack_dev','workflow_dispatch',False,False,'a'*40,[1,2]),
            ('gridl-dev/flapjack_dev','workflow_dispatch',False,False,'b'*40,None),
            ('flapjackhq/flapjack','workflow_dispatch',False,False,'a'*40,None)]:
            def evaluate(expression):
                values={'inputs.private-main':private,'inputs.source-ref':source,
                    'github.repository':repo,'github.event_name':event,'github.sha':'a'*40,
                    'needs.check-repo.outputs.trusted-candidate':str(trusted).lower(),
                    'needs.check-repo.outputs.rust-needed':'true'}
                for key,value in values.items(): expression=expression.replace(key,repr(value))
                return eval(expression.replace('&&',' and ').replace('||',' or '),
                            {'__builtins__':{},'fromJSON':json.loads})
            with self.subTest(repo=repo,event=event,source=source,private=private):
                self.assertEqual(evaluate(matrix) if evaluate(condition) else None,expected)
        self.assertIn('timeout --kill-after=60s 600s ',job)

    def test_transport_retry_source_chain_reaches_summary_without_hiding_results(self):
        for failing in [False, True]:
            with self.subTest(failing=failing):
                result, cases = self.run_workflow('private-ci.yml', failing=failing, transport_warning=True)
                self.assertEqual(result.returncode, 7 if failing else 0, result.stdout+result.stderr)
                self.assertEqual(len(cases), 8)
                self.assertEqual(len(set(cases)), 8)
                self.assertIn('connection closed before message completed', result.stderr)
                self.assertIn('connection closed before message completed', result.step_summary)
                self.assertIn('"operation": "LIST"', result.step_summary)
                self.assertIn('"index_identity": "concurrent-history-fixture"', result.step_summary)
                self.assertIn('"attempt": 1', result.step_summary)
                self.assertIn('"delay_ms": 50', result.step_summary)

    def test_two_shards_are_disjoint_complete_and_keep_all_isolated_groups(self):
        result,cases=self.run_workflow('private-ci.yml',force_shards=True)
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertEqual(len(cases),8)
        self.assertEqual(len(set(cases)),8)
        self.assertIn('ordinary::one::child',cases)

    def test_empty_ordinary_partition_never_executes_the_whole_binary(self):
        result,cases=self.run_workflow('private-ci.yml',force_shards=True,empty_ordinary=True)
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertEqual(len(cases),5)
        self.assertEqual(len(set(cases)),5)
        self.assertFalse(any(name.startswith('ordinary::') for name in cases))

    def test_slot_deadline_failure_is_visible_and_every_other_case_runs(self):
        result,cases=self.run_workflow('private-ci.yml',contract_failure=True)
        self.assertEqual(result.returncode,19,result.stdout+result.stderr)
        self.assertEqual(len(cases),8)
        self.assertEqual(len(set(cases)),8)


    def test_ambiguous_slot_contract_refuses_before_any_test_runs(self):
        result,cases=self.run_workflow('private-ci.yml',ambiguous_contract=True)
        self.assertNotEqual(result.returncode,0)
        self.assertIn('exactly one writer-slot deadline contract',result.stderr)
        self.assertEqual(cases,[])

    def test_transport_refuses_wrong_source_and_changed_candidate_bytes(self):
        workflow=(ROOT/'.github/workflows/private-ci.yml').read_text()
        step=workflow.split('      - name: Verify candidate core artifact\n',1)[1].split('      - name:',1)[0]
        body=textwrap.dedent(step.split('        run: |\n',1)[1])
        for fault in (None,'wrong-source','changed-bytes','missing-source'):
            with self.subTest(fault=fault),tempfile.TemporaryDirectory() as folder:
                root=Path(folder);artifact=root/'candidate-core';artifact.mkdir()
                binary=artifact/'core-tests';binary.write_bytes(b'compiled fixture')
                source=artifact/'SOURCE_SHA';source.write_text(('b' if fault=='wrong-source' else 'a')*40+'\n')
                (artifact/'SHA256SUMS').write_text(''.join(hashlib.sha256(path.read_bytes()).hexdigest()+'  '+path.name+'\n' for path in [binary,source]))
                if fault=='changed-bytes':binary.write_bytes(b'other executable')
                if fault=='missing-source':source.unlink()
                result=subprocess.run(['bash','-e','-c',body],env=dict(os.environ,RUNNER_TEMP=str(root),GITHUB_SHA='a'*40),capture_output=True,text=True)
                self.assertEqual(result.returncode==0,fault is None,result.stdout+result.stderr)

    def test_workflow_isolates_timing_and_executes_every_case_once(self):
        for workflow in ['private-ci.yml', 'ci.yml']:
            with self.subTest(workflow=workflow):
                result, cases = self.run_workflow(workflow)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(len(cases), 8)
                self.assertEqual(len(set(cases)), 8)

    def test_ordinary_failure_does_not_hide_timing_coverage_or_turn_green(self):
        result, cases = self.run_workflow('private-ci.yml', failing=True)
        self.assertEqual(result.returncode, 7, result.stdout + result.stderr)
        self.assertEqual(len(cases), 8)
        self.assertEqual(len(set(cases)), 8)

    def test_each_group_reports_its_wall_time_and_exit_code(self):
        # A timeout kill shows only what was printed before it, so each group
        # must report as it finishes, not only in an end-of-run summary.
        result, _ = self.run_workflow('private-ci.yml', failing=True)
        lines = re.findall(r'^candidate group (\w+): (\d+\.\d)s exit (-?\d+)$', result.stdout, re.M)
        self.assertEqual([(name, code) for name, _, code in lines],
                         [('journal', '0'), ('contract', '0'), ('ordinary', '7'), ('bounded', '0'), ('timing', '0'), ('ordinary', '7')],
                         result.stdout)

    def test_journal_failure_is_visible_and_other_coverage_still_runs(self):
        result, cases = self.run_workflow('private-ci.yml', journal_failure=True)
        self.assertEqual(result.returncode, 17, result.stdout + result.stderr)
        self.assertIn('retained journal assertion', result.stdout)
        self.assertEqual(len(cases), 8)
        self.assertEqual(len(set(cases)), 8)


if __name__ == '__main__':
    unittest.main()
