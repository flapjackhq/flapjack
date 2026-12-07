"""Replacement parts are durable metadata, never visible record changes."""
import concurrent.futures
import json
import time
from step1_probe import api, request


class ReplaceStageCases:
    def replace_stage_call(self, engine, identity, part, records):
        return request(engine.base + '/internal/ha/replace', 'POST',
                       {'tenant_id': 'docs', 'id': identity, 'part': part, 'records': records})

    def replacement_contents(self, engine):
        rows = {}
        page = 0
        while True:
            result = api(engine.base, '/1/indexes/docs/query', 'POST',
                         {'query': '', 'hitsPerPage': 500, 'page': page})
            for hit in result['hits']:
                self.assertNotIn(hit['objectID'], rows)
                rows[hit['objectID']] = {k: v for k, v in hit.items()
                                        if k not in ('_highlightResult', '_snippetResult')}
            if len(rows) >= result['nbHits']:
                self.assertEqual(len(rows), result['nbHits'])
                return rows
            self.assertTrue(result['hits'], 'pagination ended before all records')
            page += 1

    def replacement_parts(self, folder):
        root = self.root / folder / 'docs' / 'replace'
        return {str(path.relative_to(root)): path.read_bytes()
                for path in root.rglob('*') if path.is_file()}

    def wait_replacement_parts(self, folder, expected):
        deadline = time.monotonic() + 20
        while self.replacement_parts(folder) != expected:
            self.assertLess(time.monotonic(), deadline, self.replacement_parts(folder))
            time.sleep(.02)

    def replacement_rows(self):
        return [row for obj in self.logs() for row in obj['entries']
                if row['op_type'] == 'replace_stage_vectors']

    def test_ha_replace_stage_leaves_5000_records_and_restores_exact_parts(self):
        writer = self.engine()
        settings = self.metadata_call(writer, 'PUT', 'settings', {'paginationLimitedTo': 10000})
        self.wait_settings_published(writer, settings['taskID'])
        for start in range(0, 5000, 500):
            self.assertEqual(self.batch(writer, [{'objectID': f'old-{i}', 'marker': 'old'}
                                                for i in range(start, start + 500)])[0], 200)
        expected = self.replacement_contents(writer)
        self.assertEqual(len(expected), 5000)
        follower = self.engine('stage-follower', promote=False)
        for part in range(3):
            records = [{'objectID': f'new-{part}-{i}', 'marker': 'staged'} for i in range(1000)]
            code, raw, _ = self.replace_stage_call(writer, 'stage-a', part, records)
            self.assertEqual(code, 200, raw)
            self.assertEqual(self.replacement_contents(writer), expected)
            if part == 1:
                api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        parts = self.replacement_parts('data')
        self.assertEqual(set(parts), {'stage-a/0', 'stage-a/1', 'stage-a/2'})
        self.wait_replacement_parts('stage-follower', parts)
        self.assertEqual(self.replacement_contents(follower), expected)
        fresh = self.engine('stage-log-restore', promote=False)
        self.wait_replacement_parts('stage-log-restore', parts)
        self.assertEqual(self.replacement_contents(fresh), expected)
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        snap = self.engine('stage-snapshot-restore', promote=False)
        self.wait_replacement_parts('stage-snapshot-restore', parts)
        self.assertEqual(self.replacement_contents(snap), expected)
        before = self.replacement_parts('stage-follower')
        code, raw, _ = self.replace_stage_call(follower, 'stage-a', 3, [{'objectID': 'refused'}])
        if code == 200:
            self.stop_for_safety('success from a stale writer', {'response': raw.decode()})
        self.assertEqual(code, 503, raw)
        self.assertEqual(self.replacement_parts('stage-follower'), before)

    def test_ha_replace_stage_replays_kill_after_file_before_watermark(self):
        gate = self.root / 'stage-effect'
        writer = self.engine(extra_env={'FLAPJACK_HA_TEST_REPLACE_STAGE_GATE': str(gate),
                                        'TOKIO_WORKER_THREADS': '4'})
        old = {'objectID': 'old', 'marker': 'accepted'}
        code, raw, _ = self.batch(writer, [old])
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])
        before = int((self.root / 'data/docs/committed_seq').read_text())
        gate.with_suffix('.armed').write_text('arm')
        body = [{'objectID': 'new', 'marker': 'staged'}]
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(self.replace_stage_call, writer, 'crash', 0, body)
            deadline = time.monotonic() + 15
            while not gate.with_suffix('.reached').exists():
                self.assertLess(time.monotonic(), deadline, 'part-file checkpoint not reached')
                if pending.done():
                    self.fail(('stage returned before checkpoint', pending.result()))
                time.sleep(.01)
            parts = self.replacement_parts('data')
            self.assertEqual(set(parts), {'crash/0'})
            self.assertGreater(int(gate.with_suffix('.reached').read_text()), before)
            self.assertEqual(int((self.root / 'data/docs/committed_seq').read_text()), before)
            self.assertFalse(pending.done(), 'stage confirmed before its watermark')
            writer.process.kill()
            writer.process.wait()
            try:
                result = pending.result(timeout=10)
                self.assertNotEqual(result[0], 200, result)
            except (ConnectionError, OSError):
                pass
        restarted = self.engine('data')
        self.assert_acknowledged_documents(restarted, {'old': old})
        self.assertEqual(self.replacement_parts('data'), parts)
        code, raw, _ = self.replace_stage_call(restarted, 'crash', 0, body)
        self.assertEqual(code, 200, raw)
        self.assertEqual(len(self.replacement_rows()), 1)

    def test_ha_replace_stage_retry_requires_confirmation_and_rejects_stale_writer(self):
        proxy = self.proxy()
        writer = self.engine(proxy=proxy, extra_env={'FLAPJACK_HA_ACK_TIMEOUT_MS': '1500'})
        body = [{'objectID': 'new', 'marker': 'staged'}]
        proxy.mode = 'interrupt'
        self.assertEqual(self.replace_stage_call(writer, 'retry', 0, body)[0], 503)
        self.assertEqual(self.replace_stage_call(writer, 'retry', 0, body)[0], 503)
        self.assertEqual(self.replacement_rows(), [], 'unconfirmed stage reached the log')
        proxy.mode = 'normal'
        code, raw, _ = self.replace_stage_call(writer, 'retry', 0, body)
        self.assertEqual(code, 200, raw)
        self.assertEqual(len(self.replacement_rows()), 1)
        follower = self.engine('stage-next-writer', promote=False)
        self.wait_replacement_parts('stage-next-writer', self.replacement_parts('data'))
        proxy.read_error = True
        self.assertEqual(self.promote(follower, 2)[0], 200)
        before = self.replacement_parts('data')
        code, raw, _ = self.replace_stage_call(writer, 'retry', 0, body)
        if code == 200:
            self.stop_for_safety('success from a stale writer', {'response': raw.decode()})
        self.assertEqual(code, 503, raw)
        self.assertEqual(self.replacement_parts('data'), before)
        self.assertEqual(len(self.replacement_rows()), 1)

    def test_ha_replace_stage_duplicate_queued_and_gap_add_no_rows(self):
        gate = self.root / 'stage-queue'
        writer = self.engine(extra_env={'FLAPJACK_HA_TEST_METADATA_FLUSH_GATE': str(gate),
                                        'TOKIO_WORKER_THREADS': '4'})
        records = [{'objectID': 'new', 'marker': 'staged'}]
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(self.replace_stage_call, writer, 'queued', 0, records)
            try:
                deadline = time.monotonic() + 10
                while not gate.with_suffix('.reached').exists():
                    if first.done():
                        self.assertEqual(first.result()[0], 200, first.result()[1])
                    self.assertLess(time.monotonic(), deadline, 'stage never reached worker')
                    time.sleep(.01)
                second = pool.submit(self.replace_stage_call, writer, 'queued', 0, records)
                time.sleep(.1)
                self.assertFalse(second.done(), 'duplicate escaped its first queued copy')
            finally:
                gate.with_suffix('.release').write_text('release')
            for future in (first, second):
                code, raw, _ = future.result(timeout=20)
                self.assertEqual(code, 200, raw)
        self.assertEqual(len(self.replacement_rows()), 1)
        self.assertEqual(self.replace_stage_call(writer, 'queued', 0, records)[0], 200)
        self.assertEqual(len(self.replacement_rows()), 1)
        for identity, part, body in [('queued', 2, records), ('other', 1, records),
                                     ('queued', 0, [{'objectID': 'different'}])]:
            code, raw, _ = self.replace_stage_call(writer, identity, part, body)
            self.assertEqual(code, 409, raw)
            self.assertEqual(len(self.replacement_rows()), 1)
        self.assertEqual(self.replace_stage_call(writer, 'next', 0, records)[0], 200)
        self.assertEqual(set(self.replacement_parts('data')), {'next/0'})
        self.assertEqual(len(self.replacement_rows()), 2)
