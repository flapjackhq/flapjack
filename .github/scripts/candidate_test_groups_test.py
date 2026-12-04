"""Execute the actual workflow command against a controlled libtest fixture."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class CandidateGroups(unittest.TestCase):
    def run_workflow(self, workflow, failing=False, journal_failure=False):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / "executed.jsonl"
            binary = root / "core-tests"
            binary.write_text("#!" + sys.executable + "\n" + r'''
import json, os, sys
names = ['ordinary::one', 'ordinary::two', 'index::ha_log::tests::failed_journal_persistence_prevents_every_put', 'query::executor::metrics_tests::cold_budget', 'query::executor::metrics_tests::field_budget']
args = sys.argv[1:]
if '--list' in args:
    print(''.join(name + ': test\n' for name in names), end='')
    sys.exit(0)
skips = [args[i+1] for i,x in enumerate(args) if x == '--skip']
filters = [x for i,x in enumerate(args) if not x.startswith('-') and (i == 0 or args[i-1] != '--skip')]
selected = [n for n in names if not any(s in n for s in skips) and (not filters or any(f in n for f in filters))]
timing = [n for n in selected if 'metrics_tests::' in n]
journal = [n for n in selected if n.endswith('failed_journal_persistence_prevents_every_put')]
ordinary = [n for n in selected if n not in timing and n not in journal]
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
if ordinary and os.environ.get('FAIL_ORDINARY') == '1': sys.exit(7)
''')
            binary.chmod(0o700)
            text = (ROOT / '.github/workflows' / workflow).read_text()
            block = text.split('      - name: Candidate core tests\n', 1)[1].split('\n      - ', 1)[0].split('\n  clippy:', 1)[0]
            command = re.search(r'^        run: (.+)$', block, re.M).group(1)
            command = command.replace('${{ steps.candidate-build.outputs.executable }}', str(binary))
            env = {**os.environ, 'CASE_LOG': str(log), 'FAIL_ORDINARY': '1' if failing else '0', 'FAIL_JOURNAL': '1' if journal_failure else '0'}
            result = subprocess.run(['bash', '-c', command], cwd=ROOT/'engine', env=env, text=True, capture_output=True)
            cases = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
            return result, cases

    def test_workflow_isolates_timing_and_executes_every_case_once(self):
        for workflow in ['private-ci.yml', 'ci.yml']:
            with self.subTest(workflow=workflow):
                result, cases = self.run_workflow(workflow)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(len(cases), 5)
                self.assertEqual(len(set(cases)), 5)

    def test_ordinary_failure_does_not_hide_timing_coverage_or_turn_green(self):
        result, cases = self.run_workflow('private-ci.yml', failing=True)
        self.assertEqual(result.returncode, 7, result.stdout + result.stderr)
        self.assertEqual(len(cases), 5)
        self.assertEqual(len(set(cases)), 5)

    def test_journal_failure_is_visible_and_other_coverage_still_runs(self):
        result, cases = self.run_workflow('private-ci.yml', journal_failure=True)
        self.assertEqual(result.returncode, 17, result.stdout + result.stderr)
        self.assertIn('retained journal assertion', result.stdout)
        self.assertEqual(len(cases), 5)
        self.assertEqual(len(set(cases)), 5)


if __name__ == '__main__':
    unittest.main()
