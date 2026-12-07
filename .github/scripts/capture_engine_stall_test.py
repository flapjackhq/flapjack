import unittest
import tempfile
from pathlib import Path
from unittest.mock import patch
import urllib.error

from capture_engine_stall import watch, capture, process_start, health_answers


class WatchTest(unittest.TestCase):
    def run_watch(self, answers):
        now = [0.0]
        calls = []
        captured = []
        sequence = iter(answers)
        stopped = [False]

        def probe():
            try:
                answer = next(sequence)
            except StopIteration:
                stopped[0] = True
                return True
            calls.append(now[0])
            now[0] += 3 if not answer else 0.01
            return answer

        def pause(seconds):
            now[0] += seconds

        result = watch(probe, lambda: captured.append(now[0]), lambda: stopped[0],
                       interval=2, ceiling=30, clock=lambda: now[0], pause=pause)
        return result, calls, captured

    def test_unanswered_requests_capture_once_after_thirty_seconds(self):
        result, calls, captures = self.run_watch([False] * 30)
        self.assertTrue(result)
        self.assertEqual(len(captures), 1)
        self.assertGreaterEqual(captures[0] - calls[0], 30)
        self.assertLess(captures[0] - calls[0], 36)

    def test_an_answer_resets_the_unanswered_window(self):
        result, _, captures = self.run_watch([False] * 5 + [True] + [False] * 5)
        self.assertFalse(result)
        self.assertEqual(captures, [])

    def test_stopping_a_healthy_job_does_not_capture(self):
        result, _, captures = self.run_watch([True] * 20)
        self.assertFalse(result)
        self.assertEqual(captures, [])


class CaptureTest(unittest.TestCase):
    def test_http_error_is_an_answer_but_timeout_is_not(self):
        with patch('capture_engine_stall.urllib.request.urlopen', side_effect=
                   urllib.error.HTTPError('http://localhost/health', 503, 'busy', {}, None)):
            self.assertTrue(health_answers('http://localhost/health'))
        with patch('capture_engine_stall.urllib.request.urlopen', side_effect=TimeoutError):
            self.assertFalse(health_answers('http://localhost/health'))

    def fixture(self, directory):
        root = Path(directory)
        proc = root / 'proc'
        process = proc / '123'
        process.mkdir(parents=True)
        stat = '123 (thread (with spaces)) ' + ' '.join(['S'] + ['0'] * 18 + ['12345'])
        (process / 'stat').write_text(stat)
        for tid in ['123', '124']:
            task = process / 'task' / tid
            task.mkdir(parents=True)
            (task / 'stat').write_text(tid + ' (worker) S 0')
        log = root / 'server.log'
        log.write_text('engine started\n')
        return proc, process, log

    def test_unavailable_metrics_still_captures_every_thread_and_stacks(self):
        with tempfile.TemporaryDirectory() as directory:
            proc, process, log = self.fixture(directory)
            commands = []

            def run(argv, path, **kwargs):
                commands.append(argv)
                path.write_text('Thread 1\n#0 diagnostic frame\n')
                return 28 if argv[0] == 'curl' else 0

            output = Path(directory) / 'capture'
            result = capture(123, process_start(123, proc), 'http://localhost/health',
                             output, log, proc=proc, run=run)
            self.assertTrue(result['complete'])
            self.assertEqual(result['threads_observed'], 2)
            self.assertEqual((output / 'server-at-stall.log').read_text(), log.read_text())
            self.assertEqual(len((output / 'thread-states.txt').read_text().splitlines()), 2)
            self.assertEqual([args[0] for args in commands], ['ss', 'curl', 'sudo'])
            self.assertIn('set print frame-arguments none', commands[-1])
            self.assertIn('thread apply all bt', commands[-1])

    def test_success_exit_without_any_stack_frame_is_incomplete(self):
        with tempfile.TemporaryDirectory() as directory:
            proc, _, log = self.fixture(directory)

            def run(argv, path, **kwargs):
                path.write_text('Unable to attach; no stack frames')
                return 0

            result = capture(123, process_start(123, proc), 'http://localhost/health',
                             Path(directory) / 'capture', log, proc=proc, run=run)
            self.assertFalse(result['complete'])

    def test_pid_replaced_during_capture_is_never_attached(self):
        with tempfile.TemporaryDirectory() as directory:
            proc, process, log = self.fixture(directory)
            attached = []

            def run(argv, path, **kwargs):
                path.write_text('Thread 1\n#0 diagnostic frame\n')
                if argv[0] == 'curl':
                    (process / 'stat').write_text((process / 'stat').read_text().replace('12345', '54321'))
                if argv[0] == 'sudo':
                    attached.append(argv)
                return 0

            capture(123, process_start(123, proc), 'http://localhost/health',
                    Path(directory) / 'capture', log, proc=proc, run=run)
            self.assertEqual(attached, [])


if __name__ == '__main__':
    unittest.main()
