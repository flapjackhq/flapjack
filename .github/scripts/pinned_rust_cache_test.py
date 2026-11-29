import subprocess
import unittest
import re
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
                    allowed = {"false", "${{ github.ref == 'refs/heads/main' }}"}
                    if workflow.name == 'release.yml':
                        allowed.add("${{ github.ref == 'refs/heads/main' || startsWith(github.ref, 'refs/tags/') }}")
                    self.assertIsNotNone(policy, 'Rust dependency caches require an explicit writer policy')
                    self.assertIn(policy.group(1), allowed, 'PR and candidate refs must remain restore-only')
                    self.assertFalse(
                        re.search(r'(?m)^          shared-key:', step)
                        and re.search(r'(?m)^          key:', step),
                        'rust-cache ignores key when shared-key is set; put the recipe in shared-key',
                    )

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
