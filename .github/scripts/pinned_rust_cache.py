"""Keep rust-cache's installed-compiler hash pinned on fresh hosted runners."""
import os
import re
import subprocess
import sys


VERSION = re.compile(r'[0-9]+\.[0-9]+\.[0-9]+\Z')
OFFICIAL_TOOLCHAIN = re.compile(
    r'(?:[0-9]+\.[0-9]+\.[0-9]+|stable|beta|nightly)'
    r'(?:-[0-9]{4}-[0-9]{2}-[0-9]{2})?'
    r'-[A-Za-z0-9_]+(?:-[A-Za-z0-9_]+){2,}\Z'
)


def command(*args):
    return subprocess.check_output(args, text=True)


def installed_toolchains(invoke):
    return [line.split()[0] for line in invoke('rustup', 'toolchain', 'list').splitlines() if line.strip()]


def normalize_toolchains(version, *, environment=None, invoke=command):
    environment = os.environ if environment is None else environment
    if not VERSION.fullmatch(version):
        raise ValueError('the cache pin must be a numeric Rust version')
    # Never remove installations on an operator machine or persistent runner.
    if (environment.get('GITHUB_ACTIONS') != 'true'
            or environment.get('RUNNER_ENVIRONMENT') != 'github-hosted'):
        raise ValueError('toolchain normalization requires a fresh GitHub-hosted runner')
    installed = installed_toolchains(invoke)
    active = invoke('rustup', 'show', 'active-toolchain').split()[0]
    if not active.startswith(version + '-') or active not in installed:
        raise ValueError('the active pinned toolchain must be installed before normalization')
    if (len(installed) != len(set(installed))
            or any(not OFFICIAL_TOOLCHAIN.fullmatch(name) for name in installed)):
        raise ValueError('refusing an unrecognized Rust toolchain installation')
    removed = [name for name in installed if name != active]
    for name in removed:
        invoke('rustup', 'toolchain', 'uninstall', name)
    if installed_toolchains(invoke) != [active]:
        raise ValueError('only the pinned Rust toolchain may remain before caching')
    return removed


if __name__ == '__main__':
    if len(sys.argv) != 2:
        raise SystemExit('usage: pinned_rust_cache.py <numeric-toolchain-version>')
    removed = normalize_toolchains(sys.argv[1])
    print('Pinned Rust cache toolchains verified; removed:', ', '.join(removed) or 'none')
    print('Runner CPU count:', os.cpu_count())
    if sys.platform.startswith('linux'):
        with open('/proc/cpuinfo', encoding='utf-8') as cpuinfo:
            for line in cpuinfo:
                if line.startswith('model name'):
                    print('Runner CPU model:', line.split(':', 1)[1].strip())
                    break
