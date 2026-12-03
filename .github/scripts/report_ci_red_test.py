import unittest
from report_ci_red import current_red, label_for


def run(sha='current', conclusion='failure', date='2026-11-05T10:00:00Z', branch='main', status='completed'):
    return dict(headSha=sha, conclusion=conclusion, createdAt=date, headBranch=branch, status=status)


class RedReportingTest(unittest.TestCase):
    def test_latest_green_replaces_prior_failure(self):
        self.assertEqual(current_red([run(), run(conclusion='success', date='2026-11-05T11:00:00Z')], set(), 'current'), [])

    def test_cancelled_run_does_not_hide_red(self):
        red = run()
        self.assertEqual(current_red([red, run(conclusion='cancelled', date='2026-11-05T11:00:00Z')], set(), 'current'), [red])

    def test_current_main_and_open_pr_only(self):
        red_pr = run(sha='pr', branch='work')
        self.assertEqual(current_red([run(sha='old'), red_pr, run(sha='closed', branch='closed')], {'pr'}, 'current'), [red_pr])

    def test_new_running_attempt_does_not_erase_completed_failure(self):
        red = run()
        self.assertEqual(current_red([red, run(status='in_progress', date='2026-11-05T11:00:00Z')], set(), 'current'), [red])

    def test_dedup_key_is_stable_and_separates_branch_and_workflow(self):
        self.assertEqual(label_for('repo', 'nightly', 'main'), label_for('repo', 'nightly', 'main'))
        self.assertNotEqual(label_for('repo', 'nightly', 'main'), label_for('repo', 'union', 'main'))
        self.assertNotEqual(label_for('repo', 'CI', 'one'), label_for('repo', 'CI', 'two'))

class BeadsReportingTest(unittest.TestCase):
    def invoke(self, issues, failing_create=False):
        import subprocess
        from unittest import mock
        import report_ci_red as reporter
        repo, workflow = 'owner/repo', 'ci.yml'
        failed = dict(run(), name='CI', databaseId=7, url='https://github.com/owner/repo/actions/runs/7', event='push')
        def read(args):
            if args[0] == 'bd':
                return issues
            if args[1] == 'pr':
                return []
            return [failed]
        with mock.patch.object(reporter, 'SOURCES', ((repo, workflow),)), \
             mock.patch.object(reporter, 'read_json', side_effect=read), \
             mock.patch.object(reporter.subprocess, 'check_output', return_value='current\n'), \
             mock.patch.object(reporter.subprocess, 'run') as create:
            if failing_create:
                create.side_effect = subprocess.CalledProcessError(1, 'bd')
            reporter.main()
            return create

    def test_new_red_creates_one_bead_with_evidence(self):
        create = self.invoke([])
        self.assertEqual(create.call_count, 1)
        args = create.call_args.args[0]
        self.assertEqual(args[:2], ['bd', 'create'])
        self.assertEqual(args[args.index('--external-ref') + 1], 'https://github.com/owner/repo/actions/runs/7')

    def test_existing_open_bead_deduplicates_but_closed_bead_allows_recurrence(self):
        label = label_for('owner/repo', 'ci.yml', 'main')
        self.assertFalse(self.invoke([dict(labels=[label], status='open')]).called)
        self.assertTrue(self.invoke([dict(labels=[label], status='closed')]).called)

    def test_beads_write_failure_is_not_hidden(self):
        import subprocess
        with self.assertRaises(subprocess.CalledProcessError):
            self.invoke([], failing_create=True)


class AdvisoryReportingTest(unittest.TestCase):
    def test_consecutive_red_advisory_hours_create_one_bead(self):
        from unittest import mock
        import report_ci_red as reporter
        repo, workflow = 'gridl-dev/flapjack_dev', 'advisories.yml'
        # Replay the vulnerable version through the real npm policy owner before
        # feeding its failure to the existing scheduled-run reporting path.
        import json
        import os
        import subprocess
        import tempfile
        from pathlib import Path
        root = Path(__file__).resolve().parents[2]
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory)
            report = fixture / 'audit.json'
            report.write_text(json.dumps({
                'auditReportVersion': 2,
                'vulnerabilities': {'react-router': {
                    'name': 'react-router', 'version': '6.30.4', 'severity': 'high',
                    'via': [{'url': 'https://github.com/advisories/GHSA-x8j4-g9rr-8j87',
                             'severity': 'high'}],
                }},
                'metadata': {'vulnerabilities': {
                    'info': 0, 'low': 0, 'moderate': 0, 'high': 1, 'critical': 0, 'total': 1,
                }},
            }))
            npm = fixture / 'npm'
            npm.write_text('#!/bin/sh\ncat "$AUDIT_FIXTURE"\nexit 1\n')
            npm.chmod(0o755)
            gate = subprocess.run(
                ['bash', str(root / 'engine/dashboard/scripts/audit_gate.sh'), directory],
                env=dict(os.environ, PATH=directory + os.pathsep + os.environ['PATH'],
                         AUDIT_FIXTURE=str(report)), capture_output=True, text=True,
            )
        self.assertEqual(gate.returncode, 1, gate.stdout + gate.stderr)
        self.assertIn('high=1', gate.stdout + gate.stderr)
        issues, created = [], []
        hour = ['2026-12-02T16:47:00Z']

        def read(args):
            if args[0] == 'bd':
                return issues
            if args[1] == 'pr':
                return []
            if args[args.index('--workflow') + 1] != workflow:
                return []
            run_id = 47 if hour[0].endswith('16:47:00Z') else 48
            return [dict(run(date=hour[0]), name='Dependency advisories',
                         databaseId=run_id,
                         url=f'https://github.com/gridl-dev/flapjack_dev/actions/runs/{run_id}',
                         event='schedule')]

        def create(args, **kwargs):
            created.append(args)
            issues.append(dict(status='open', labels=args[args.index('--labels') + 1].split(',')))

        # Exercise the actual source registry: missing advisories.yml must fail.
        with mock.patch.object(reporter, 'read_json', side_effect=read), \
             mock.patch.object(reporter.subprocess, 'check_output', return_value='current\n'), \
             mock.patch.object(reporter.subprocess, 'run', side_effect=create):
            reporter.main()
            hour[0] = '2026-12-02T17:47:00Z'
            reporter.main()
        self.assertEqual(len(created), 1)
        self.assertIn(label_for(repo, workflow, 'main'), issues[0]['labels'])
        self.assertEqual(created[0][created[0].index('--external-ref') + 1],
                         'https://github.com/gridl-dev/flapjack_dev/actions/runs/47')


class PrivateAdvisoryGuardTest(unittest.TestCase):
    def test_every_advisory_job_is_guarded_from_the_public_mirror(self):
        import re
        from pathlib import Path
        root = Path(__file__).resolve().parents[2]
        workflow = (root / '.github/workflows/advisories.yml').read_text()
        jobs = workflow.split('\njobs:\n', 1)[1]
        blocks = re.findall(r'^  ([\w-]+):\n(.*?)(?=^  [\w-]+:\n|\Z)', jobs,
                            re.MULTILINE | re.DOTALL)
        self.assertTrue(blocks, 'the workflow must contain advisory jobs')
        for name, block in blocks:
            with self.subTest(job=name):
                guard = re.search(r'^    if: (.+)$', block, re.MULTILINE)
                self.assertIsNotNone(guard, 'publicly mirrored job must have a repository guard')
                self.assertEqual(guard.group(1), "github.repository == 'gridl-dev/flapjack_dev'")
