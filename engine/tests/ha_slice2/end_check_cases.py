"""Waiting probes must not confuse a cheap miss with confirmed end-of-log."""
import hashlib
import json
import time


class EndCheckCases:
    def test_idle_writer_uses_cheap_misses_without_refreshing_end(self):
        engine = self.engine(extra_env={'FLAPJACK_HA_POLL_INTERVAL_MS': '100'})
        before = self.status(engine)
        time.sleep(.7)
        after = self.status(engine)
        self.assertEqual(after['role'], 'writer')
        self.assertGreaterEqual(after['s3']['get_requests'] - before['s3']['get_requests'], 3)
        self.assertEqual(after['s3']['list_requests'] - before['s3']['list_requests'], 0)
        self.assertIsInstance(before['end_confirmed_at_ms'], int)
        self.assertEqual(after['end_confirmed_at_ms'], before['end_confirmed_at_ms'])

    def test_idle_checks_are_single_get_and_do_not_refresh_end_timestamp(self):
        engine = self.engine(promote=False, extra_env={
            'FLAPJACK_HA_POLL_INTERVAL_MS': '100'})
        before = self.status(engine)
        time.sleep(.7)
        after = self.status(engine)
        gets = after['s3']['get_requests'] - before['s3']['get_requests']
        lists = after['s3']['list_requests'] - before['s3']['list_requests']
        self.assertGreaterEqual(gets, 3)
        self.assertEqual(lists, 0, 'waiting polls or the trim observer listed metadata')
        self.assertIsInstance(before['end_confirmed_at_ms'], int)
        self.assertEqual(after['end_confirmed_at_ms'], before['end_confirmed_at_ms'],
                         'a cheap missing-slot GET refreshed authoritative end')
        self.measurements['idle_cheap_probe'] = {
            'interval_ms': 100, 'window_seconds': .7,
            'get_requests': gets, 'list_requests': lists,
            'timestamp_unchanged': True}

    def test_waiting_read_error_clears_end_confirmation(self):
        proxy = self.proxy()
        engine = self.engine('read-error-follower', proxy=proxy, promote=False,
                             extra_env={'FLAPJACK_HA_POLL_INTERVAL_MS': '100'})
        self.assertIsInstance(self.status(engine)['end_confirmed_at_ms'], int)
        proxy.read_error = True
        deadline = time.monotonic() + 5
        while self.status(engine)['end_confirmed_at_ms'] is not None:
            self.assertLess(time.monotonic(), deadline, 'failed GET left end confirmed')
            time.sleep(.02)
        proxy.read_error = False
        deadline = time.monotonic() + 5
        while self.status(engine)['end_confirmed_at_ms'] is None:
            self.assertLess(time.monotonic(), deadline, 'full recovery check did not run')
            time.sleep(.02)
        self.assertEqual(self.status(engine)['role'], 'follower')

    def test_promotion_forces_full_hole_check_after_cheap_waits(self):
        engine = self.engine(promote=False, extra_env={
            'FLAPJACK_HA_POLL_INTERVAL_MS': '100'})
        self.assertIsInstance(self.status(engine)['end_confirmed_at_ms'], int)
        time.sleep(.3)
        # A fresh fixture has never admitted a document. Inject a higher slot,
        # rather than deleting any accepted operation or takeover record.
        foreign = {
            'format': 1, 'record_type': 'takeover',
            'index_identity': self.identities['docs'], 'tenant_id': 'docs',
            'slot': 2, 'batch_id': 'end-check-hole-fixture',
            'digest': hashlib.sha256(b'[]').hexdigest(),
            'promotion_number': 2, 'writer_id': 'foreign',
            'previous_hash': 'missing-one', 'entries': []}
        key = f"log/{self.identities['docs']}/{2:020}"
        self.assertEqual(self.remote(key, 'PUT', json.dumps(foreign).encode(),
                                     {'If-None-Match': '*'})[0], 200)
        status, body, _ = self.promote(engine, 1)
        self.assertEqual(status, 409, body)
        self.assertIsNone(self.status(engine)['end_confirmed_at_ms'])
        self.assertEqual(self.remote(key[:-20] + f'{1:020}')[0], 404)
        self.assertEqual(self.batch(engine, [{'objectID': 'refused'}])[0], 503)
