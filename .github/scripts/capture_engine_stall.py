"""Watch a CI engine's direct health route and retain one bounded stall capture."""
import argparse
import json
import os
import re
from pathlib import Path
import shutil
import signal
import subprocess
import time
import urllib.error
import urllib.request
from urllib.parse import urlsplit, urlunsplit


def watch(probe, capture, stopping, *, interval=3, ceiling=30,
          clock=time.monotonic, pause=time.sleep):
    unanswered_since = None
    while not stopping():
        started = clock()
        if probe():
            unanswered_since = None
        else:
            if unanswered_since is None:
                unanswered_since = started
            if clock() - unanswered_since >= ceiling:
                capture()
                return True
        pause(interval)
    return False


def health_answers(url):
    try:
        with urllib.request.urlopen(url, timeout=3):
            return True
    except urllib.error.HTTPError:
        return True  # An HTTP error is an answer, not an unresponsive process.
    except (OSError, urllib.error.URLError):
        return False


def process_start(pid, proc=Path('/proc')):
    try:
        # comm can contain spaces and parentheses; starttime is field22.
        return (proc / str(pid) / 'stat').read_text().rsplit(')', 1)[1].split()[19]
    except (OSError, IndexError):
        return None


def command(argv, destination, *, timeout, input_text=None):
    with destination.open('w') as output:
        process = subprocess.Popen(argv, stdin=subprocess.PIPE if input_text else subprocess.DEVNULL,
                                   stdout=output, stderr=subprocess.STDOUT,
                                   text=True, start_new_session=True)
        try:
            process.communicate(input=input_text, timeout=timeout)
            return process.returncode
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            return 124


def capture(pid, start, url, output, server_log, *, proc=Path('/proc'), run=command):
    output.mkdir(parents=True, exist_ok=True)
    result = {'pid': pid, 'starttime': start, 'captured_at_unix': time.time(), 'commands': {}}
    shutil.copyfile(server_log, output / 'server-at-stall.log')
    same_process = start is not None and process_start(pid, proc) == start
    result['same_process'] = same_process
    states = []
    if same_process:
        for task in sorted((proc / str(pid) / 'task').glob('*/stat')):
            try:
                states.append(task.read_text().strip())
            except FileNotFoundError:
                pass  # A thread may finish during the snapshot.
    (output / 'thread-states.txt').write_text('\n'.join(states) + '\n')
    result['threads_observed'] = len(states)
    result['commands']['ss'] = run(['ss', '-lntp'], output / 'listeners.log', timeout=5)
    parts = urlsplit(url)
    metrics = urlunsplit((parts.scheme, parts.netloc, '/metrics', '', ''))
    key = os.environ.get('FLAPJACK_ADMIN_KEY', '')
    if '\n' in key or '\r' in key or '"' in key or '\\' in key:
        raise ValueError('invalid diagnostic credential')
    config = f'header = "x-algolia-api-key: {key}"\n' if key else ''
    result['commands']['metrics'] = run(
        ['curl', '--silent', '--show-error', '--max-time', '5', '--config', '-', metrics],
        output / 'metrics.log', timeout=7, input_text=config)
    still_same = same_process and process_start(pid, proc) == start
    result['same_process_before_stacks'] = still_same
    if still_same:
        # Suppress argument values: stack frames must not disclose request credentials.
        result['commands']['stacks'] = run(
            ['sudo', '-n', 'gdb', '-nx', '-batch', '-ex', 'set pagination off',
             '-ex', 'set print frame-arguments none', '-p', str(pid),
             '-ex', 'thread apply all bt', '-ex', 'detach'],
            output / 'threads.log', timeout=35)
    frames = output / 'threads.log'
    result['stack_frames_present'] = frames.exists() and bool(
        re.search(r'^\s*#0\s', frames.read_text(), re.MULTILINE))
    result['complete'] = (
        result['commands']['ss'] == 0 and
        (not same_process or
         (bool(states) and result['commands'].get('stacks') == 0 and
          result['stack_frames_present'])))
    # /metrics is deliberately optional: it may be stalled with /health.
    (output / 'capture.json').write_text(json.dumps(result, indent=2) + '\n')
    return result


def write_status(output, value):
    temporary = output / 'status.tmp'
    temporary.write_text(json.dumps(value, indent=2) + '\n')
    temporary.replace(output / 'status.json')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('mode', choices=['watch', 'finish'])
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--pid', type=int)
    parser.add_argument('--url', default='http://127.0.0.1:7700/health')
    parser.add_argument('--server-log', type=Path)
    args = parser.parse_args()
    output = args.output
    output.mkdir(parents=True, exist_ok=True)
    if args.mode == 'finish':
        if not (output / 'watchdog.log').exists():
            return 0  # Startup never armed a watchdog.
        (output / 'stop').touch()
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            try:
                status = json.loads((output / 'status.json').read_text())
                if status['state'] in ('stopped', 'captured', 'error'):
                    return 0 if status.get('complete') else 1
            except FileNotFoundError:
                pass
            time.sleep(.2)
        return 1
    if args.pid is None or args.server_log is None:
        parser.error('watch requires --pid and --server-log')
    stopped = False

    def stop(_signal, _frame):
        nonlocal stopped
        stopped = True

    signal.signal(signal.SIGTERM, stop)
    start = process_start(args.pid)
    result = None
    write_status(output, {'state': 'armed', 'pid': args.pid, 'starttime': start})

    def snapshot():
        nonlocal result
        write_status(output, {'state': 'capturing', 'pid': args.pid})
        result = capture(args.pid, start, args.url, output / 'stall', args.server_log)

    try:
        captured = watch(lambda: health_answers(args.url), snapshot,
                         lambda: stopped or (output / 'stop').exists())
        complete = result['complete'] if captured else True
        write_status(output, {'state': 'captured' if captured else 'stopped', 'complete': complete})
        return 0 if complete else 1
    except Exception as error:
        # Do not serialize exception arguments, which may contain request headers.
        write_status(output, {'state': 'error', 'complete': False, 'error_type': type(error).__name__})
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
