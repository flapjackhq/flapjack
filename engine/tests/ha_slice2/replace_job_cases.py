"""Engine-owned replacement job: one job per id, one open job per destination."""
import concurrent.futures
import hashlib
import json
import threading
import time
from step1_probe import api, ensure_writer, request


def job_id(label):
    # The API sends an opaque hex digest; the engine must accept it as is.
    return hashlib.sha256(label.encode()).hexdigest()


class ReplaceJobCases:
    def job_start(self, engine, identity, source='second', destination='docs', timeout=60):
        code, raw, _ = request(engine.base + '/internal/ha/replace/start', 'POST',
                               {'id': identity, 'source': source, 'destination': destination},
                               timeout=timeout)
        return code, (json.loads(raw) if code == 200 else raw.decode(errors='replace'))

    def job_state(self, engine, identity, destination='docs'):
        code, raw, _ = request(engine.base + f'/internal/ha/replace/{identity}?destination={destination}')
        return code, (json.loads(raw) if code == 200 else raw.decode(errors='replace'))

    def wait_job(self, engine, identity, phases=('committed', 'failed'), timeout=120):
        deadline = time.monotonic() + timeout
        while True:
            code, body = self.job_state(engine, identity)
            self.assertEqual(code, 200, body)
            if body['phase'] in phases:
                return body
            self.assertLess(time.monotonic(), deadline, body)
            time.sleep(.02)

    def wait_gate(self, gate, timeout=60):
        deadline = time.monotonic() + timeout
        while not gate.with_suffix('.reached').exists():
            self.assertLess(time.monotonic(), deadline, 'job gate was not reached')
            time.sleep(.01)

    def index_contents(self, engine, tenant):
        rows, page = {}, 0
        while True:
            result = api(engine.base, f'/1/indexes/{tenant}/query', 'POST',
                         {'query': '', 'hitsPerPage': 1000, 'page': page})
            for hit in result['hits']:
                rows[hit['objectID']] = {k: v for k, v in hit.items()
                                         if k not in ('_highlightResult', '_snippetResult')}
            if len(rows) >= result['nbHits'] or not result['hits']:
                return rows
            page += 1

    def fill(self, engine, tenant, label, count):
        records = [{'objectID': f'{label}-{i}', 'gen': label, 'n': i} for i in range(count)]
        for start in range(0, count, 500):
            code, raw, _ = self.batch(engine, records[start:start+500], tenant=tenant)
            self.assertEqual(code, 200, raw)
            self.wait_settings_published(engine, json.loads(raw)['taskID'], tenant=tenant)
        return {r['objectID']: r for r in records}

    def job_writer(self, extra_env=None, source_records=1500, proxy=None):
        """A writer of docs (three old records) and of the temp 'second'."""
        writer = self.engine(extra_env=extra_env, proxy=proxy)
        settings = self.metadata_call(writer, 'PUT', 'settings', {'paginationLimitedTo': 10000})
        self.wait_settings_published(writer, settings['taskID'])
        old = self.fill(writer, 'docs', 'old', 3)
        new = self.fill(writer, 'second', 'new', source_records)
        return writer, old, new

    def job_commit_rows(self, identity):
        return [row for obj in self.logs() for row in obj['entries']
                if row['op_type'] == 'replace_commit' and row['payload']['id'] == identity]

    def test_ha_replace_job_commits_once_and_same_id_answers_same_job(self):
        writer, old, new = self.job_writer()
        identity = job_id('commits-once')
        code, body = self.job_start(writer, identity)
        self.assertEqual(code, 200, body)
        self.assertEqual((body['id'], body['destination'], body['source']), (identity, 'docs', 'second'))
        final = self.wait_job(writer, identity)
        self.assertEqual(final['phase'], 'committed', final)
        self.assertEqual(final['state'], f"committed {final['seq']}")
        self.assertEqual(self.index_contents(writer, 'docs'), new)
        self.assertEqual(len(self.job_commit_rows(identity)), 1)
        rows = self.logs()
        # Same id after commit: the same job and no new row, even once the temp is gone.
        self.assertEqual(self.job_start(writer, identity), (200, final))
        self.assertEqual(self.job_state(writer, identity), (200, final))
        self.assertEqual(self.logs(), rows)
        # Same id naming another replacement is refused.
        self.assertEqual(self.job_start(writer, identity, source='third-temp')[0], 409)
        self.assertEqual(self.job_state(writer, job_id('unknown'))[0], 404)
        follower = self.engine('job-follower', promote=False)
        for call in (lambda: self.job_start(follower, identity),
                     lambda: self.job_start(follower, job_id('follower-new')),
                     lambda: self.job_state(follower, identity),
                     lambda: self.job_state(follower, job_id('unknown'))):
            code, body = call()
            self.assertEqual(code, 409, body)
        self.assertEqual(self.job_start(writer, job_id('missing-temp'), source='nothere')[0], 404)

    def test_ha_replace_job_one_job_per_id_second_id_and_foreign_part_zero_conflict(self):
        gate = self.root / 'job-parts'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_JOB_PART_GATE': str(gate),
                                            'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('concurrent')
        gate.with_suffix('.armed').write_text('arm')
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=20) as pool:
                answers = list(pool.map(lambda _: self.job_start(writer, identity), range(20)))
            self.assertTrue(all(code == 200 and body['id'] == identity for code, body in answers), answers)
            self.wait_gate(gate)
            self.assertEqual(self.job_state(writer, identity)[1]['state'], 'staging 1')
            code, body = self.job_start(writer, job_id('second-id'))
            self.assertEqual(code, 409, body)
            staged = self.replacement_parts('data')
            self.assertEqual(set(staged), {f'{identity}/0'})
            # An import's part 0 would discard the job's stage on every peer.
            code, raw, _ = self.replace_stage_call(writer, 'import', 0, [{'objectID': 'import'}])
            self.assertEqual(code, 409, raw)
            self.assertEqual(self.replacement_parts('data'), staged)
        finally:
            gate.with_suffix('.release').write_text('release')
        final = self.wait_job(writer, identity)
        self.assertEqual(final['phase'], 'committed', final)
        self.assertEqual(self.index_contents(writer, 'docs'), new)
        self.assertEqual(len(self.job_commit_rows(identity)), 1)
        # Once the job ended another id starts, and imports stage as today.
        later = job_id('after-concurrent')
        self.assertEqual(self.job_start(writer, later)[0], 200)
        self.assertEqual(self.wait_job(writer, later)['phase'], 'committed')
        self.assertEqual(self.replace_stage_call(writer, 'import', 0, [{'objectID': 'import'}])[0], 200)

    def test_ha_replace_job_start_answers_while_write_queue_is_blocked(self):
        gate = self.root / 'queue-blocked'
        writer, old, new = self.job_writer()
        writer.close()
        writer = self.engine(extra_env={'FLAPJACK_HA_TEST_METADATA_FLUSH_GATE': str(gate),
                                        'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('blocked-queue')
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            blocker = pool.submit(request, writer.base + '/1/indexes/docs/settings', 'PUT',
                                  {'paginationLimitedTo': 9000})
            try:
                self.wait_gate(gate)
                # The docs worker is held inside a metadata operation. Start
                # must answer without the queue, a snapshot or part 0.
                code, body = self.job_start(writer, identity, timeout=10)
                self.assertEqual(code, 200, body)
                self.assertEqual(body['state'], 'staging 0')
                self.assertFalse(gate.with_suffix('.release').exists())
            finally:
                gate.with_suffix('.release').write_text('release')
            self.assertEqual(blocker.result(timeout=30)[0], 200)
        final = self.wait_job(writer, identity)
        self.assertEqual(final['phase'], 'committed', final)
        self.assertEqual(self.index_contents(writer, 'docs'), new)

    def test_ha_replace_job_kill_mid_staging_fails_and_second_replace_succeeds(self):
        gate = self.root / 'kill-staging'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_JOB_PART_GATE': str(gate),
                                            'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('killed-staging')
        gate.with_suffix('.armed').write_text('arm')
        self.assertEqual(self.job_start(writer, identity)[0], 200)
        self.wait_gate(gate)
        writer.process.kill(); writer.process.wait(); writer.close()
        gate.with_suffix('.armed').unlink()
        writer = self.engine('data')
        code, body = self.job_state(writer, identity)
        self.assertEqual((code, body['state']), (200, 'failed restarted'), body)
        self.assertEqual(self.index_contents(writer, 'docs'), old)
        self.assertEqual(self.job_commit_rows(identity), [])
        # The record stays decided: a repeated start answers the failure.
        self.assertEqual(self.job_start(writer, identity)[1]['state'], 'failed restarted')
        again = job_id('after-killed-staging')
        self.assertEqual(self.job_start(writer, again)[0], 200)
        self.assertEqual(self.wait_job(writer, again)['phase'], 'committed')
        self.assertEqual(self.index_contents(writer, 'docs'), new)
        self.assertEqual(len(self.job_commit_rows(again)), 1)

    def test_ha_replace_job_kill_after_commit_row_reports_committed_once(self):
        gate = self.root / 'kill-commit'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(gate),
                                            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': 'before_commit',
                                            'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('killed-commit')
        gate.with_suffix('.armed').write_text('arm')
        self.assertEqual(self.job_start(writer, identity)[0], 200)
        self.wait_gate(gate)
        self.assertEqual(self.job_state(writer, identity)[1]['state'], 'committing')
        writer.process.kill(); writer.process.wait(); writer.close()
        writer = self.engine('data')
        # Committed once the recovered row is confirmed in the log.
        body = self.wait_job(writer, identity)
        self.assertEqual(body['phase'], 'committed', body)
        self.assertEqual(self.index_contents(writer, 'docs'), new)
        self.assertEqual(self.job_start(writer, identity), (200, body))
        deadline = time.monotonic() + 20
        while not self.job_commit_rows(identity):
            self.assertLess(time.monotonic(), deadline, 'recovered commit row never uploaded')
            time.sleep(.05)
        self.assertEqual(len(self.job_commit_rows(identity)), 1)
        self.assertEqual(self.job_commit_rows(identity)[0]['seq'], body['seq'])

    def test_ha_replace_job_fails_when_source_retired(self):
        gate = self.root / 'retire-source'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_JOB_PART_GATE': str(gate),
                                            'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('retired-source')
        gate.with_suffix('.armed').write_text('arm')
        try:
            self.assertEqual(self.job_start(writer, identity)[0], 200)
            self.wait_gate(gate)
            code, raw, _ = request(writer.base + '/internal/ha/indexes', 'DELETE', {
                'tenant_id': 'second', 'identity': self.identities['second'], 'retire': True})
            self.assertEqual(code, 200, raw)
        finally:
            gate.with_suffix('.release').write_text('release')
        final = self.wait_job(writer, identity)
        self.assertEqual(final['state'], 'failed source index is gone or is not the named temp', final)
        self.assertEqual(self.index_contents(writer, 'docs'), old)
        self.assertEqual(self.job_commit_rows(identity), [])

    def test_ha_replace_job_fails_when_destination_retired(self):
        gate = self.root / 'retire-destination'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_JOB_PART_GATE': str(gate),
                                            'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('retired-destination')
        gate.with_suffix('.armed').write_text('arm')
        try:
            self.assertEqual(self.job_start(writer, identity)[0], 200)
            self.wait_gate(gate)
            code, raw, _ = request(writer.base + '/internal/ha/indexes', 'DELETE', {
                'tenant_id': 'docs', 'identity': self.identities['docs'], 'retire': True})
            self.assertEqual(code, 200, raw)
        finally:
            gate.with_suffix('.release').write_text('release')
        # The destination is no longer this engine's to answer for (409), so
        # read the job's durable record.
        record = self.wait_failed_record(identity)
        self.assertEqual(record['reason'], 'destination is deleted', record)
        self.assertEqual(self.job_state(writer, identity)[0], 409)
        self.assertEqual(self.job_commit_rows(identity), [])

    def wait_failed_record(self, identity, timeout=60):
        path = self.root / 'data' / '.ha_replace_jobs' / f'{identity}.json'
        deadline = time.monotonic() + timeout
        while True:
            record = json.loads(path.read_text()) if path.exists() else {}
            if record.get('phase') == 'failed':
                return record
            self.assertLess(time.monotonic(), deadline, record)
            time.sleep(.02)

    def test_ha_replace_job_fails_when_writer_changes(self):
        gate = self.root / 'writer-changes'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_JOB_PART_GATE': str(gate),
                                            'TOKIO_WORKER_THREADS': '4'})
        follower = self.engine('job-new-writer', promote=False)
        identity = job_id('writer-changes')
        gate.with_suffix('.armed').write_text('arm')
        try:
            self.assertEqual(self.job_start(writer, identity)[0], 200)
            self.wait_gate(gate)
            number = self.status(writer)['promotion_number'] + 1
            self.assertEqual(self.promote(follower, number)[0], 200)
        finally:
            gate.with_suffix('.release').write_text('release')
        self.wait_failed_record(identity)
        self.assertEqual(self.job_commit_rows(identity), [])
        self.assertEqual(self.index_contents(follower, 'docs'), old)
        # The deposed engine answers 409 for the job it no longer owns.
        self.assertEqual(self.job_state(writer, identity)[0], 409)

    def test_ha_replace_job_fails_without_three_times_source_size_free(self):
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_JOB_FREE_BYTES': '1'})
        identity = job_id('no-disk')
        self.assertEqual(self.job_start(writer, identity)[0], 200)
        final = self.wait_job(writer, identity)
        self.assertEqual(final['phase'], 'failed', final)
        self.assertIn('less than three times the source', final['reason'])
        self.assertEqual(self.replacement_parts('data'), {})
        self.assertEqual(self.index_contents(writer, 'docs'), old)

    # -- review r1 corrections ------------------------------------------------

    def vector_job_writer(self, extra_env=None):
        """docs and the temp 'second' both declare one userProvided embedder."""
        initial = self.engine()
        initial.process.kill(); initial.process.wait(); initial.close()
        for tenant in ('docs', 'second'):
            settings = self.root / 'data' / tenant / 'settings.json'
            value = json.loads(settings.read_text()) if settings.exists() else {}
            value['embedders'] = {'default': {'source': 'userProvided', 'dimensions': 3}}
            settings.write_text(json.dumps(value))
        env = {'FLAPJACK_HA_TEST_QUERY_VECTOR': '[1,0,0]', **(extra_env or {})}
        writer = self.engine(extra_env=env)
        # Followers restore docs' embedder settings from this snapshot.
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        code, raw, _ = self.batch(writer, [{'objectID': 'old', 'title': 'old',
                                            '_vectors': {'default': [1.0, 0.0, 0.0]}}])
        self.assertEqual(code, 200, raw)
        return writer, env

    def vector_hits(self, engine):
        result = api(engine.base, '/1/indexes/docs/query', 'POST', {
            'query': 'semantic-probe', 'hybrid': {'embedder': 'default', 'semanticRatio': 1},
            'hitsPerPage': 1000})
        self.assertFalse(result.get('message'), result)
        return [hit['objectID'] for hit in result['hits']]

    def test_ha_replace_job_copies_each_records_vectors_to_writer_and_follower(self):
        writer, env = self.vector_job_writer()
        records = [{'objectID': 'v-a', 'title': 'a', '_vectors': {'default': [1.0, 0.0, 0.0]}},
                   {'objectID': 'v-b', 'title': 'b', '_vectors': {'default': [0.8, 0.6, 0.0]}},
                   {'objectID': 'v-c', 'title': 'c', '_vectors': {'default': [0.0, 1.0, 0.0]}},
                   {'objectID': 'plain', 'title': 'no vector'}]
        code, raw, _ = self.batch(writer, records, tenant='second')
        self.assertEqual(code, 200, raw)
        follower = self.engine('job-vector-follower', promote=False, extra_env=env)
        identity = job_id('vectors')
        self.assertEqual(self.job_start(writer, identity)[0], 200)
        final = self.wait_job(writer, identity)
        self.assertEqual(final['phase'], 'committed', final)
        expected = {'v-a', 'v-b', 'v-c', 'plain'}
        self.assertEqual(set(self.index_contents(writer, 'docs')), expected)
        # Ordered by similarity to [1,0,0]: the temp's exact vectors, and none
        # for the record that had none.
        self.assertEqual(self.vector_hits(writer), ['v-a', 'v-b', 'v-c'])
        deadline = time.monotonic() + 30
        while set(self.index_contents(follower, 'docs')) != expected:
            self.assertLess(time.monotonic(), deadline, 'follower did not apply the commit')
            time.sleep(.05)
        self.assertEqual(self.vector_hits(follower), ['v-a', 'v-b', 'v-c'])

    def test_ha_replace_job_committed_when_end_check_read_fails(self):
        proxy = self.proxy()
        writer, old, new = self.job_writer(proxy=proxy)
        identity = job_id('end-check-read-fails')
        fired = threading.Event()

        def fail_reads_from_the_commit_row_on(path, wire):
            if any(row['op_type'] == 'replace_commit' for row in json.loads(wire)['entries']):
                proxy.read_error = True
                fired.set()
        proxy.before_log_put = fail_reads_from_the_commit_row_on
        try:
            self.assertEqual(self.job_start(writer, identity)[0], 200)
            self.assertTrue(fired.wait(60), 'commit row never uploaded')
            # Let the job's end check run into the failed reads.
            time.sleep(3)
            record = json.loads((self.root / 'data' / '.ha_replace_jobs' / f'{identity}.json').read_text())
            self.assertNotEqual(record['phase'], 'failed', record)
        finally:
            proxy.before_log_put = None
            proxy.read_error = False
        deadline = time.monotonic() + 30
        while True:
            code, body = self.job_state(writer, identity)
            if code == 200 and body['phase'] in ('committed', 'failed'):
                break
            self.assertLess(time.monotonic(), deadline, (code, body))
            time.sleep(.05)
        rows = self.job_commit_rows(identity)
        self.assertEqual(len(rows), 1)
        self.assertEqual(body['state'], f"committed {rows[0]['seq']}", body)
        self.assertEqual(self.index_contents(writer, 'docs'), new)

    def test_ha_replace_job_restart_then_import_commit_before_first_read_stays_committed(self):
        gate = self.root / 'restart-import'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_COMMIT_GATE': str(gate),
                                            'FLAPJACK_HA_TEST_REPLACE_COMMIT_PHASE': 'before_commit',
                                            'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('restart-import')
        gate.with_suffix('.armed').write_text('arm')
        self.assertEqual(self.job_start(writer, identity)[0], 200)
        self.wait_gate(gate)
        writer.process.kill(); writer.process.wait(); writer.close()
        writer = self.engine('data')
        # Another id's import commits before anyone asks about the job.
        self.assertEqual(self.replace_stage_call(writer, 'import', 0, [{'objectID': 'import'}])[0], 200)
        self.assertEqual(self.replace_commit_call(writer, 'import', 1)[0], 200)
        self.assertEqual(set(self.index_contents(writer, 'docs')), {'import'})
        deadline = time.monotonic() + 20
        while not self.job_commit_rows(identity):
            self.assertLess(time.monotonic(), deadline, 'recovered commit row never uploaded')
            time.sleep(.05)
        code, body = self.job_state(writer, identity)
        self.assertEqual((code, body['state']), (200, f"committed {self.job_commit_rows(identity)[0]['seq']}"), body)

    @staticmethod
    def folder_bytes(path):
        return sum(p.stat().st_size for p in path.rglob('*') if p.is_file() and not p.is_symlink())

    def test_ha_replace_job_retry_after_failed_stage_credits_the_stage_it_discards(self):
        gate = self.root / 'failed-stage'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_JOB_PART_GATE': str(gate),
                                            'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('failed-stage')
        gate.with_suffix('.armed').write_text('arm')
        self.assertEqual(self.job_start(writer, identity)[0], 200)
        self.wait_gate(gate)
        writer.process.kill(); writer.process.wait(); writer.close()
        gate.with_suffix('.armed').unlink()
        stage = self.root / 'data/docs/replace' / identity
        leftover = self.folder_bytes(stage)
        source = self.folder_bytes(self.root / 'data/second')
        self.assertGreater(leftover, 10000)
        # Free space as if the failed stage had used it: enough for a retry
        # only when the stage that the retry's part 0 discards is credited.
        free = 3 * source - leftover // 2
        writer = self.engine('data', extra_env={'FLAPJACK_HA_TEST_REPLACE_JOB_FREE_BYTES': str(free)})
        self.assertEqual(self.job_state(writer, identity)[1]['state'], 'failed restarted')
        self.assertLess(abs(self.folder_bytes(self.root / 'data/second') - source), leftover // 4)
        retry = job_id('retry-after-failed-stage')
        self.assertEqual(self.job_start(writer, retry)[0], 200)
        final = self.wait_job(writer, retry)
        self.assertEqual(final['phase'], 'committed', final)
        self.assertEqual(self.index_contents(writer, 'docs'), new)
        self.assertFalse(stage.exists())

    def test_ha_replace_job_graceful_stop_reads_failed_restarted(self):
        gate = self.root / 'graceful-stop'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_JOB_PART_GATE': str(gate),
                                            'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('graceful-stop')
        gate.with_suffix('.armed').write_text('arm')
        self.assertEqual(self.job_start(writer, identity)[0], 200)
        self.wait_gate(gate)
        writer.process.terminate(); writer.process.wait(timeout=60); writer.close()
        gate.with_suffix('.armed').unlink()
        writer = self.engine('data')
        code, body = self.job_state(writer, identity)
        self.assertEqual((code, body['state']), (200, 'failed restarted'), body)
        self.assertEqual(self.index_contents(writer, 'docs'), old)

    def test_ha_replace_job_refuses_a_source_this_engine_does_not_write(self):
        writer, old, new = self.job_writer()
        other = self.engine('job-temp-writer', promote=False)
        ensure_writer(other, 'second')
        deadline = time.monotonic() + 30
        while api(writer.base, '/internal/ha/status?tenant_id=second')['writable']:
            # A write makes the deposed engine discover the takeover.
            self.batch(writer, [{'objectID': 'probe'}], tenant='second')
            self.assertLess(time.monotonic(), deadline, 'old temp writer never stepped down')
            time.sleep(.1)
        rows = self.logs()
        code, body = self.job_start(writer, job_id('foreign-temp'))
        self.assertEqual(code, 409, body)
        self.assertIn('source', body)
        self.assertEqual(self.logs(), rows)
        self.assertEqual(self.index_contents(writer, 'docs'), old)

    def test_ha_replace_job_fails_when_source_recreated_under_same_name(self):
        gate = self.root / 'recreated-source'
        writer, old, new = self.job_writer({'FLAPJACK_HA_TEST_REPLACE_JOB_PART_GATE': str(gate),
                                            'TOKIO_WORKER_THREADS': '4'})
        identity = job_id('recreated-source')
        gate.with_suffix('.armed').write_text('arm')
        try:
            self.assertEqual(self.job_start(writer, identity)[0], 200)
            self.wait_gate(gate)
            # Delete the temp, then create it again under the same name.
            code, raw, _ = request(writer.base + '/internal/ha/indexes', 'DELETE', {
                'tenant_id': 'second', 'identity': self.identities['second'], 'retire': True})
            self.assertEqual(code, 200, raw)
            again = self.registration_body('second', self.identities['second'] + '-recreated')
            code, raw, _ = self.register(writer, again)
            self.assertEqual(code, 202, raw)
            self.wait_registered(writer, 'second')
        finally:
            gate.with_suffix('.release').write_text('release')
        final = self.wait_job(writer, identity)
        self.assertEqual(final['state'], 'failed source index is gone or is not the named temp', final)
        self.assertEqual(self.job_commit_rows(identity), [])
        self.assertEqual(self.index_contents(writer, 'docs'), old)

    def test_ha_replace_job_commit_lost_to_a_takeover_never_reads_committed(self):
        proxy = self.proxy()
        writer, old, new = self.job_writer(proxy=proxy)
        other = self.engine('job-takeover', promote=False)
        identity = job_id('lost-commit')
        held = threading.Event()

        def hold_the_commit_row(path, wire):
            row = json.loads(wire)
            if row['tenant_id'] == 'docs' and any(
                    entry['op_type'] == 'replace_commit' for entry in row['entries']):
                proxy.allow_log_through = row['slot'] - 1
                held.set()
        proxy.before_log_put = hold_the_commit_row
        try:
            # 1. The writer appends and applies the commit row; its upload is held.
            self.assertEqual(self.job_start(writer, identity)[0], 200)
            self.assertTrue(held.wait(60), 'commit row upload never attempted')
            self.assertTrue(proxy.blocked_log_put.wait(30))
            self.assertEqual(self.index_contents(writer, 'docs'), new)
            # Applied but not confirmed in the log: committing, never committed.
            self.assertEqual(self.job_state(writer, identity)[1]['state'], 'committing')
            # 2. Another engine is promoted; the held upload loses.
            number = self.status(writer)['promotion_number'] + 1
            self.assertEqual(self.promote(other, number)[0], 200)
        finally:
            proxy.before_log_put = None
            proxy.allow_log_through = None
        deadline = time.monotonic() + 30
        while self.status(writer)['writable']:
            self.assertLess(time.monotonic(), deadline, 'deposed writer kept writing')
            time.sleep(.05)
        self.assertEqual(self.job_commit_rows(identity), [])
        # 3. The deposed engine restarts and restores from the log.
        writer.process.kill(); writer.process.wait(); writer.close()
        writer = self.engine('data', proxy=proxy, promote=False)
        # 4. It becomes the writer again: the job must not read committed.
        deadline = time.monotonic() + 60
        while True:
            code, raw, _ = self.promote(writer, number + 1)
            if code == 200:
                break
            self.assertLess(time.monotonic(), deadline, raw)
            time.sleep(.2)
        self.assertEqual(self.job_commit_rows(identity), [])
        self.assertEqual(self.index_contents(writer, 'docs'), old)
        code, body = self.job_state(writer, identity)
        self.assertEqual((code, body['state']), (200, 'failed commit row not in the log'), body)
        self.assertEqual(self.job_start(writer, identity)[1]['state'], 'failed commit row not in the log')

    def test_ha_replace_job_carries_the_batch_published_just_before_its_start(self):
        # The client waits for its last temp batch to read `published`, then
        # moves the temp, which starts the job. The task reads published only
        # after the temp's reader reloaded (pipeline off: finalization.rs
        # finalize_committed_batch before mark_task_succeeded; pipeline on:
        # ha_rows::apply_rows before the task alter), so the job's searcher,
        # opened at once, holds that batch.
        writer, old, new = self.job_writer(source_records=10)
        expected = dict(new)
        for round in range(200):
            records = [{'objectID': f'late-{round}-{i}', 'gen': 'late', 'n': i} for i in range(5)]
            code, raw, _ = self.batch(writer, records, tenant='second')
            self.assertEqual(code, 200, raw)
            self.wait_settings_published(writer, json.loads(raw)['taskID'], tenant='second', timeout=60)
            identity = job_id(f'published-order-{round}')
            code, body = self.job_start(writer, identity)
            self.assertEqual(code, 200, body)
            expected.update({r['objectID']: r for r in records})
            final = self.wait_job(writer, identity)
            self.assertEqual(final['phase'], 'committed', final)
            contents = self.index_contents(writer, 'docs')
            missing = sorted(r['objectID'] for r in records if r['objectID'] not in contents)
            self.assertEqual(missing, [], f'round {round}')
            self.assertEqual(contents, expected, f'round {round}')

    def test_ha_replace_then_retire_repeats_same_identity_after_restart(self):
        """The engine half of move: replace, then replay the source retirement."""
        gate = self.root / 'replace-then-retire'
        writer, _, expected = self.job_writer(source_records=300, extra_env={
            'FLAPJACK_HA_TEST_RETIRE_GATE': str(gate),
            'FLAPJACK_HA_TEST_RETIRE_TENANT': 'second',
            'FLAPJACK_HA_TEST_RETIRE_PHASE': 'after_mark',
        })
        identity = job_id('replace-then-retire-restart')
        code, body = self.job_start(writer, identity)
        self.assertEqual(code, 200, body)
        final = self.wait_job(writer, identity)
        self.assertEqual(final['phase'], 'committed', final)
        self.assertEqual(self.index_contents(writer, 'docs'), expected)
        retirement = {'tenant_id': 'second', 'identity': self.identities['second'],
                      'retire': True}
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            retiring = pool.submit(request, writer.base + '/internal/ha/indexes',
                                   'DELETE', retirement)
            try:
                reached = gate.with_suffix('.reached')
                deadline = time.monotonic() + 60
                while not reached.exists() or reached.read_text() != 'after_mark':
                    self.assertLess(time.monotonic(), deadline,
                                    'retirement did not finish writing its after_mark checkpoint')
                    time.sleep(.01)
                self.assertEqual(reached.read_text(), 'after_mark')
                registry = json.loads((self.root / 'data/.ha-indexes.json').read_text())
                self.assertIn(['second', self.identities['second']],
                              registry['retired_identities'])
                self.assertTrue((self.root / 'data/second').is_dir(),
                                'kill must precede the local source removal')
                writer.process.kill()
                writer.process.wait()
            finally:
                gate.with_suffix('.release').write_text('continue')
            try:
                response = retiring.result(timeout=5)
                self.assertEqual(response[0], 503, response[1])
            except OSError:
                pass
        restarted = self.engine(promote=False)
        # The caller repeats the SAME retirement identity after an uncertain
        # answer. Startup holds the marked identity; it never reopens its writer.
        code, raw, _ = request(restarted.base + '/1/indexes/second/stale', 'PUT',
                               {'objectID': 'stale', 'gen': 'must-refuse'})
        if code == 200:
            self.stop_for_safety('200 from a stale writer', {'phase': 'retirement restart',
                                                          'response': raw.decode()})
        self.assertEqual(code, 503, raw)
        code, raw, _ = request(restarted.base + '/internal/ha/indexes', 'DELETE', retirement)
        self.assertIn(code, (200, 503), raw)
        if code == 200:
            self.assertFalse((self.root / 'data/second').exists(),
                             '200 must mean local retirement is complete')
        deadline = time.monotonic() + 20
        while ((self.root / 'data/second').exists() or
               request(restarted.base + '/internal/ha/status?tenant_id=second')[0] != 404):
            self.assertLess(time.monotonic(), deadline, 'replayed source retirement did not finish')
            time.sleep(.01)
        self.assertEqual(request(restarted.base + '/internal/ha/status?tenant_id=second')[0], 404)
        self.assertEqual(request(restarted.base + '/1/indexes/second/new-0')[0], 404)
        retired = self.root / 'data/.retired_indexes'
        deadline = time.monotonic() + 20
        while retired.exists() and any(retired.iterdir()):
            self.assertLess(time.monotonic(), deadline, 'retired source files were not erased')
            time.sleep(.01)
        actual = self.index_contents(restarted, 'docs')
        missing = [key for key, record in expected.items() if actual.get(key) != record]
        if missing:
            self.stop_for_safety('acknowledged write lost', {'phase': 'replace-then-retire replay',
                                'missing_or_changed': sorted(missing)})
        self.assertEqual(actual, expected)
        self.assertEqual(len(self.job_commit_rows(identity)), 1)
        code, raw, _ = request(restarted.base + '/1/indexes/docs/operation', 'POST',
                               {'operation': 'move', 'destination': 'second'})
        self.assertEqual(code, 409, raw)
        self.measurements['replace_then_retire_replay'] = {
            'destination_records': len(expected), 'same_retirement_identity': True,
            'source_absent': True, 'retired_folders_drained': True,
            'go_move_intent_replayed_by_engine': False,
        }
