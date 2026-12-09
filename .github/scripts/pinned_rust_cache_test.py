import subprocess
import unittest
import re
import json
import os
import tempfile
import sys
from pathlib import Path

from pinned_rust_cache import normalize_toolchains


PIN = '1.95.0'
ACTIVE = PIN + '-x86_64-unknown-linux-gnu'
HOSTED = {'GITHUB_ACTIONS': 'true', 'RUNNER_ENVIRONMENT': 'github-hosted'}


class FakeRustup:
    def __init__(self, installed=None, active=ACTIVE, fail=False, retain=False):
        self.installed = list(installed if installed is not None else [ACTIVE, 'stable-x86_64-unknown-linux-gnu'])
        self.active, self.fail, self.retain = active, fail, retain
        self.calls = []

    def __call__(self, *args):
        self.calls.append(args)
        if args == ('rustup', 'toolchain', 'list'):
            return '\n'.join(name + (' (active, default)' if name == self.active else '') for name in self.installed) + '\n'
        if args == ('rustup', 'show', 'active-toolchain'):
            return self.active + ' (default)\n'
        if args[:3] == ('rustup', 'toolchain', 'uninstall'):
            if self.fail:
                raise subprocess.CalledProcessError(1, args)
            if not self.retain:
                self.installed.remove(args[3])
            return ''
        raise AssertionError(args)


class PinnedRustCache(unittest.TestCase):
    def test_shared_cache_names_cannot_silently_ignore_recipe_keys(self):
        workflows = Path(__file__).resolve().parents[2] / '.github/workflows'
        for workflow in workflows.glob('*.yml'):
            for step in re.split(r'(?m)^      - ', workflow.read_text())[1:]:
                if 'Swatinem/rust-cache@' not in step:
                    continue
                with self.subTest(workflow=workflow.name, step=step.splitlines()[0]):
                    policy = re.search(r'(?m)^          save-if: (.+)$', step)
                    allowed = {"false", "${{ github.ref == 'refs/heads/main' }}",
                               "${{ github.ref == 'refs/heads/main' && github.event_name == 'push' }}"}
                    if workflow.name == 'release-build-validation.yml':
                        allowed.add("${{ github.repository == 'flapjackhq/flapjack' && github.ref == 'refs/heads/main' }}")
                    if workflow.name == 'release.yml':
                        allowed.add("${{ github.ref == 'refs/heads/main' || startsWith(github.ref, 'refs/tags/') }}")
                    self.assertIsNotNone(policy, 'Rust dependency caches require an explicit writer policy')
                    self.assertIn(policy.group(1), allowed, 'PR and candidate refs must remain restore-only')
                    self.assertFalse(
                        re.search(r'(?m)^          shared-key:', step)
                        and re.search(r'(?m)^          key:', step),
                        'rust-cache ignores key when shared-key is set; put the recipe in shared-key',
                    )

    def test_release_validation_never_saves_a_private_or_candidate_cache(self):
        path = Path(__file__).resolve().parents[2] / '.github/workflows/release-build-validation.yml'
        condition = re.search(r'(?m)^          save-if: (.+)$', path.read_text()).group(1)
        expression = condition.removeprefix('${{ ').removesuffix(' }}').replace('&&', ' and ')
        expression = expression.replace('github.repository', 'repository').replace('github.ref', 'ref')
        for repository in ('gridl-dev/flapjack_dev', 'flapjackhq/flapjack', 'other/repo'):
            for ref in ('refs/heads/main', 'refs/heads/public-candidate/test', 'refs/pull/457/merge', 'refs/tags/v1.0.37'):
                with self.subTest(repository=repository, ref=ref):
                    actual = eval(expression, {'__builtins__': {}}, {'repository':repository, 'ref':ref})
                    self.assertEqual(actual, repository == 'flapjackhq/flapjack' and ref == 'refs/heads/main')

    def test_private_core_builder_keeps_the_public_candidate_cache_environment(self):
        from private_candidate_parity_test import parser, ROOT

        def cache_environment(workflow, job):
            block = parser._jobs_from_workflow((ROOT / workflow).read_text())[job]
            job_env = re.search(r'(?m)^    env:\n((?:      [^\n]+\n)+)', block).group(1)
            step = next(step for step in re.split(r'(?m)^      - ', block)[1:]
                        if 'Swatinem/rust-cache@' in step)
            step_env = re.search(r'(?m)^        env:\n((?:          [^\n]+\n)+)', step)
            recipe = dict(re.findall(r'^\s+(\w+): (.+)$', job_env, re.MULTILINE))
            if step_env:
                recipe.update(re.findall(r'^\s+(\w+): (.+)$', step_env.group(1), re.MULTILINE))
            return recipe

        self.assertEqual(
            cache_environment('.github/workflows/private-ci.yml', 'candidate'),
            cache_environment('.github/workflows/ci.yml', 'rust-tests-fast'),
            'compiler parallelism must not fork the shared candidate dependency cache',
        )

    def test_ha_builder_normalizes_actual_hosted_toolchains_before_cache_restore(self):
        from private_candidate_parity_test import parser, ROOT
        block = parser._jobs_from_workflow((ROOT / '.github/workflows/private-ci.yml').read_text())['ha-build']
        steps = re.split(r'(?m)^      - ', block)[1:]
        normalizers = [step for step in steps if 'pinned_rust_cache.py' in step]
        self.assertEqual(len(normalizers), 1, 'HA restore must use the existing pinned-toolchain owner')
        cache = next(i for i, step in enumerate(steps) if 'Swatinem/rust-cache@' in step)
        self.assertLess(steps.index(normalizers[0]), cache)
        command = re.search(r'(?m)^        run: (.+)$', normalizers[0]).group(1)
        command = command.replace("${{ steps.rust-toolchain.outputs.toolchain }}", PIN)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            state = root / 'installed.json'
            state.write_text(json.dumps([ACTIVE, 'stable-x86_64-unknown-linux-gnu']))
            rustup = root / 'rustup'
            rustup.write_text('#!' + sys.executable + '\n' + """
import json, os, sys
from pathlib import Path
path = Path(os.environ['FAKE_RUSTUP_STATE'])
installed = json.loads(path.read_text())
args = sys.argv[1:]
if args == ['toolchain', 'list']:
    print('\\n'.join(installed))
elif args == ['show', 'active-toolchain']:
    print(installed[0])
elif args[:2] == ['toolchain', 'uninstall'] and len(args) == 3:
    installed.remove(args[2]); path.write_text(json.dumps(installed))
else:
    raise SystemExit('unexpected fake rustup command')
""")
            rustup.chmod(0o755)
            env = dict(os.environ, **HOSTED, FAKE_RUSTUP_STATE=str(state))
            env['PATH'] = str(root) + os.pathsep + env['PATH']
            result = subprocess.run(['bash', '-c', command], cwd=ROOT, env=env,
                                    text=True, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(json.loads(state.read_text()), [ACTIVE])

    def test_cold_ha_main_grows_its_cache_and_warm_pr_is_restore_only(self):
        from private_candidate_parity_test import parser, ROOT
        jobs = parser._jobs_from_workflow((ROOT / '.github/workflows/private-ci.yml').read_text())
        steps = [step for step in re.split(r'(?m)^      - ', jobs['ha-build'])[1:]
                 if 'Swatinem/rust-cache@' in step]
        candidate = re.search(r'(?m)^          shared-key: (.+)$', jobs['candidate']).group(1)
        # The service keys are immutable; the candidate entry predates the HA
        # server's additional dependency fingerprints.
        backend = {candidate: {'core-dependency'}}

        def expression(raw, event, outputs):
            raw = raw.removeprefix('${{').removesuffix('}}').strip()
            raw = raw.replace('github.ref', repr('refs/heads/main' if event == 'push' else 'refs/pull/1/merge'))
            raw = raw.replace('github.event_name', repr(event))
            raw = re.sub(r'steps\.([a-z-]+)\.outputs\.cache-hit',
                         lambda m: repr(outputs[m[1]]), raw)
            raw = raw.replace('&&', ' and ').replace('||', ' or ')
            return eval(raw.replace('false', 'False').replace('true', 'True')
                        if raw in {'false', 'true'} else raw, {'__builtins__': {}}, {})

        def execute(event):
            workspace, outputs, downloads, saves = set(), {}, [], []
            for step in steps:
                condition = re.search(r'(?m)^        if: (.+)$', step)
                if condition and not expression(condition.group(1), event, outputs):
                    continue
                key = re.search(r'(?m)^          shared-key: (.+)$', step).group(1)
                hit = key in backend
                identifier = re.search(r'(?m)^        id: (.+)$', step)
                if identifier: outputs[identifier.group(1)] = 'true' if hit else 'false'
                if hit: workspace.update(backend[key]); downloads.append(key)
                policy = re.search(r'(?m)^          save-if: (.+)$', step).group(1)
                saves.append((key, expression(policy, event, outputs), hit))
            workspace.add('server-dependency')  # the actual build fills the miss
            for key, allowed, hit in reversed(saves):
                if allowed and not hit and key not in backend: backend[key] = set(workspace)
            return downloads

        before = {key: set(value) for key, value in backend.items()}
        execute('pull_request')
        self.assertEqual(backend, before, 'a cold PR must not populate either cache')
        execute('push')
        full = [key for key, value in backend.items() if value == {'core-dependency', 'server-dependency'}]
        self.assertEqual(len(full), 1, 'a successful main HA build must retain its additional dependencies')
        self.assertNotEqual(full[0], candidate)
        self.assertEqual(backend[candidate], {'core-dependency'})
        before = {key: set(value) for key, value in backend.items()}
        self.assertEqual(execute('pull_request'), full, 'a warm HA hit must not download the candidate cache again')
        self.assertEqual(backend, before, 'PRs may not write either cache')

    def test_only_the_active_pinned_toolchain_survives(self):
        fake = FakeRustup([ACTIVE, 'stable-x86_64-unknown-linux-gnu', 'nightly-2026-11-20-x86_64-unknown-linux-gnu', '1.94.0-x86_64-unknown-linux-gnu'])
        removed = normalize_toolchains(PIN, environment=HOSTED, invoke=fake)
        self.assertEqual(fake.installed, [ACTIVE])
        self.assertEqual(set(removed), {'stable-x86_64-unknown-linux-gnu', 'nightly-2026-11-20-x86_64-unknown-linux-gnu', '1.94.0-x86_64-unknown-linux-gnu'})
        self.assertNotIn(('rustup', 'toolchain', 'uninstall', ACTIVE), fake.calls)

    def test_local_and_persistent_runners_are_refused_before_any_command(self):
        for env in ({}, {'GITHUB_ACTIONS': 'true', 'RUNNER_ENVIRONMENT': 'self-hosted'}, {'RUNNER_ENVIRONMENT': 'github-hosted'}):
            with self.subTest(environment=env):
                fake = FakeRustup()
                with self.assertRaisesRegex(ValueError, 'fresh GitHub-hosted'):
                    normalize_toolchains(PIN, environment=env, invoke=fake)
                self.assertEqual(fake.calls, [])

    def test_missing_or_inactive_pin_cannot_remove_any_toolchain(self):
        for fake in (FakeRustup(active='stable-x86_64-unknown-linux-gnu'), FakeRustup(installed=['stable-x86_64-unknown-linux-gnu'])):
            with self.subTest(active=fake.active, installed=fake.installed):
                with self.assertRaisesRegex(ValueError, 'active pinned'):
                    normalize_toolchains(PIN, environment=HOSTED, invoke=fake)
                self.assertFalse(any('uninstall' in call for call in fake.calls))

    def test_unknown_custom_installation_is_refused_before_removal(self):
        fake = FakeRustup([ACTIVE, 'custom-compiler'])
        with self.assertRaisesRegex(ValueError, 'unrecognized'):
            normalize_toolchains(PIN, environment=HOSTED, invoke=fake)
        self.assertFalse(any('uninstall' in call for call in fake.calls))

    def test_removal_errors_and_leftover_installations_remain_failures(self):
        with self.assertRaises(subprocess.CalledProcessError):
            normalize_toolchains(PIN, environment=HOSTED, invoke=FakeRustup(fail=True))
        with self.assertRaisesRegex(ValueError, 'only the pinned'):
            normalize_toolchains(PIN, environment=HOSTED, invoke=FakeRustup(retain=True))

    def test_invalid_pin_is_refused_before_any_command(self):
        fake = FakeRustup()
        with self.assertRaisesRegex(ValueError, 'numeric'):
            normalize_toolchains('stable', environment=HOSTED, invoke=fake)
        self.assertEqual(fake.calls, [])


if __name__ == '__main__':
    unittest.main()
