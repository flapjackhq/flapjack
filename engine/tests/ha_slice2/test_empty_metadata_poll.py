"""Publication polling retries only the documented bounded read refusal."""
import json
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'ha_slice1'))
import empty_metadata_cases as module


class Clock:
    now = 0.

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


REFUSAL = (503, json.dumps({
    'message': 'Index is temporarily unavailable', 'status': 503}).encode(), {'Retry-After': '1'})
PUBLISHED = (200, b'{"status":"published"}', {})


class MetadataPollTests(unittest.TestCase):
    def wait(self):
        module.EmptyMetadataCases.wait_empty_metadata_task(
            self, SimpleNamespace(base='http://fixture'), 'docs', 1)

    def test_allowed_refusal_recovers_and_honors_header(self):
        clock = Clock()
        with patch.object(module, 'time', clock), patch.object(
                module, 'request', side_effect=[REFUSAL, PUBLISHED]) as request:
            self.wait()
            self.assertEqual(request.call_count, 2)
            self.assertEqual(clock.now, 1)
            self.assertEqual([call.kwargs['timeout'] for call in request.call_args_list], [15, 14])

    def test_original_pending_and_absence_cases_remain(self):
        replies = [(404, b'{}', {}), (200, b'{"status":"notPublished"}', {}), PUBLISHED]
        with patch.object(module, 'time', Clock()), patch.object(
                module, 'request', side_effect=replies) as request:
            self.wait()
            self.assertEqual(request.call_count, 3)

    def test_bad_hint_or_other_refusal_fails_without_retry(self):
        for reply in [(503, REFUSAL[1], {}), (503, REFUSAL[1], {'Retry-After': '2'}),
                      (503, b'{"message":"other","status":503}', {'Retry-After': '1'}),
                      (500, b'{}', {})]:
            with self.subTest(reply=reply), patch.object(module, 'time', Clock()), patch.object(
                    module, 'request', side_effect=[reply, PUBLISHED]) as request:
                with self.assertRaises(AssertionError):
                    self.wait()
                self.assertEqual(request.call_count, 1)

    def test_permanent_allowed_refusal_still_fails_in_existing_bound(self):
        clock = Clock()
        with patch.object(module, 'time', clock), patch.object(
                module, 'request', side_effect=[REFUSAL] * 16) as request:
            with self.assertRaisesRegex(AssertionError, '15s'):
                self.wait()
            self.assertEqual(clock.now, 15)
            self.assertEqual(request.call_count, 15)

    def test_expired_budget_does_not_accept_a_late_success(self):
        clock = Clock()

        def late(*args, **kwargs):
            clock.now = 16
            return PUBLISHED

        with patch.object(module, 'time', clock), patch.object(
                module, 'request', side_effect=late) as request:
            with self.assertRaises(AssertionError):
                self.wait()
            self.assertEqual(request.call_count, 1)


if __name__ == '__main__':
    unittest.main()
