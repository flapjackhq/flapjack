"""Published36 forward hops: fenced same-root upgrade and empty-follower takeover."""
import json
from contextlib import ExitStack
from pathlib import Path
import tempfile
import time

from handoff import assert_records, caught_up, published, stop_gracefully, write, view
from http_proof import Proxy
from step1_probe import Engine, api, ensure_writer, request


def pair(writer, follower):
    states = caught_up(writer, follower)
    assert states[0]['identity'] == states[1]['identity'], states
    assert [state['state'] for state in states] == ['writer', 'following'], states
    assert all(state['promotion_intent'] is None for state in states), states
    return [{key: state[key] for key in ('identity', 'promotion_number', 'writer_id',
            'last_applied_slot', 'source_seq', 'state')} for state in states]


def assert_released_fence(status):
    assert status == {'active': False}, status


def checked_receipt(receipt, runtime, transaction, root, count):
    assert set(receipt) == {'schemaVersion', 'kind', 'runtime', 'transactionId', 'dataRoot', 'inventory'}, receipt
    assert type(receipt['schemaVersion']) is int and receipt['schemaVersion'] == 1 and receipt['kind'] == 'flapjack_shutdown_inventory', receipt
    assert receipt['runtime'] == runtime, 'receipt belongs to another build'
    assert receipt['transactionId'] == transaction, 'receipt belongs to another fence'
    stat = root.stat()
    assert receipt['dataRoot'] == {'path': str(root.resolve()), 'device': stat.st_dev, 'inode': stat.st_ino}, receipt
    assert receipt['inventory'] == [{'indexId': 'docs', 'documentCount': count}], receipt


def run_case(predecessor, candidate, store, output, work_dir, tail):
    label = 'unconfirmed-suffix' if tail else 'acknowledged-prefix'
    bucket, prefix = store.case('first-hop-' + label)
    engines = []
    result = {'passed': False, 'unconfirmed_suffix': tail, 'phase': 'setup'}
    proxy = Proxy(store)
    environment = {**store.env(proxy), 'FLAPJACK_HA_S3_LOG': '1', 'FLAPJACK_HA_PIPELINE': '1',
        'FLAPJACK_S3_BUCKET': bucket, 'FLAPJACK_S3_REGION': store.region,
        'FLAPJACK_HA_S3_PREFIX': prefix, 'FLAPJACK_HA_INDEX_IDENTITIES': json.dumps({'docs': 'first-hop-docs'}),
        'FLAPJACK_SNAPSHOT_INTERVAL': '0', 'FLAPJACK_HA_ACK_TIMEOUT_MS': '1500',
        'RAYON_NUM_THREADS': '2', 'TOKIO_WORKER_THREADS': '2'}
    with tempfile.TemporaryDirectory(prefix='ha-first-hop-', dir=work_dir) as temporary:
        root = Path(temporary)
        data = root / 'writer'
        def start(binary, path):
            engine = Engine(binary, path, environment, startup_timeout=120)
            engines.append(engine)
            return engine
        try:
            writer = start(predecessor, data)
            old_build = api(writer.base, '/internal/build-info')
            assert old_build['version'] == '1.0.36' and old_build['profile'] == 'release', old_build
            assert old_build['revision'] == 'fab7c36d041e137114d58535d8a7695b05ae8773', old_build
            assert 'fence_control_settle' not in old_build['features'], old_build
            result['published36_initial_fence'] = api(writer.base, '/internal/release-write-fence/status')
            assert_released_fence(result['published36_initial_fence'])
            ensure_writer(writer)
            write(writer, 'batch', body={'requests': [{'action': 'addObject', 'body': {
                'objectID': 'acknowledged', 'marker': 'before-fence'}}]})
            api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
            follower = start(predecessor, root / 'follower')
            result['initial_pair'] = pair(writer, follower)
            expected = {'acknowledged': {'marker': 'before-fence'}}
            if tail:
                proxy.allow_log_through = result['initial_pair'][0]['last_applied_slot']
                status, _, _ = request(writer.base + '/1/indexes/docs/batch', 'POST', {
                    'requests': [{'action': 'addObject', 'body': {'objectID': 'unconfirmed', 'marker': 'retained-local'}}]})
                assert status == 503, ('suffix must not have been acknowledged', status)
                assert proxy.blocked_log_put.wait(5), 'suffix never reached the upload attempt'
                with proxy.lock:
                    blocked = [row for row in proxy.puts if json.loads(row['body'])['slot'] > proxy.allow_log_through]
                assert blocked and all(store.request(row['path'])[0] == 404 for row in blocked), 'suffix already exists remotely'
                result['suffix_response'] = status
                result['suffix_remote_absent'] = True
                expected['unconfirmed'] = {'marker': 'retained-local'}
            transaction = 'first-hop-' + label
            api(writer.base, '/internal/release-write-fence/acquire', 'POST', {'transactionId': transaction})
            result['fenced_pair'] = pair(writer, follower)
            assert result['fenced_pair'][0]['source_seq'] == result['initial_pair'][0]['source_seq']
            code, raw, _ = request(writer.base + '/internal/ha/settle/docs', 'POST', {})
            assert code == 503 and 'release upgrade' in json.loads(raw)['message'], (code, raw)
            receipt_path = root / 'shutdown-inventory.json'
            assert not receipt_path.exists(), 'a fresh first-hop root must not have an old receipt'
            result['phase'] = 'checked-old-stop'
            stop_gracefully(writer)
            receipt = json.loads(receipt_path.read_text())
            checked_receipt(receipt, old_build, transaction, data, len(expected))
            result['old_receipt'] = receipt
            result['old_exit'] = writer.process.returncode
            proxy.allow_log_through = None
            result['phase'] = 'candidate-start'
            writer = start(candidate, data)
            build = api(writer.base, '/internal/build-info')
            assert 'fence_control_settle' in build['features'], build
            result['candidate_build'] = build
            fence = api(writer.base, '/internal/release-write-fence/status')
            assert fence == {'active': True, 'transactionId': transaction}, fence
            code, _, _ = request(writer.base + '/1/indexes/docs/batch', 'POST', {
                'requests': [{'action': 'addObject', 'body': {'objectID': 'must-stay-refused'}}]})
            assert code == 503, code
            settled = api(writer.base, '/internal/ha/settle/docs', 'POST', {})
            published(writer, settled['taskID'])
            assert api(writer.base, '/internal/release-write-fence/status') == fence
            result['settle_task'] = settled['taskID']
            result['candidate_pair'] = pair(writer, follower)
            for key in ('identity', 'promotion_number', 'writer_id'):
                assert result['candidate_pair'][0][key] == result['fenced_pair'][0][key], ('leadership changed', key)
            for engine in (writer, follower):
                assert_records(engine, expected)
            if tail:
                assert result['candidate_pair'][0]['source_seq'] > result['fenced_pair'][0]['source_seq']
            api(writer.base, '/internal/release-write-fence/release', 'POST', {'transactionId': transaction})
            assert_released_fence(api(writer.base, '/internal/release-write-fence/status'))
            write(writer, 'batch', body={'requests': [{'action': 'addObject', 'body': {'objectID': 'after-release'}}]})
            expected['after-release'] = {}
            result['released_pair'] = pair(writer, follower)
            for engine in (writer, follower):
                assert_records(engine, expected)
            result.update(passed=True, phase='complete', records_on_each_copy=len(expected))
            return result
        except BaseException as error:
            result['error'] = str(error)
            raise
        finally:
            errors = []
            for engine in reversed(engines):
                try:
                    if engine.process.poll() is None:
                        stop_gracefully(engine)
                    else:
                        assert engine.process.returncode == 0, ('unexpected engine exit', engine.process.returncode)
                except Exception as error:
                    errors.append(str(error))
                finally:
                    try:
                        engine.close()
                    except Exception as error:
                        errors.append(str(error))
            proxy.close()
            if errors:
                result.update(passed=False, cleanup_errors=errors)
            for log in root.glob('*.log'):
                (output / (label + '-' + log.name)).write_text('\n'.join(log.read_text(errors='replace').splitlines()[-200:]) + '\n')
            (output / (label + '.json')).write_text(json.dumps(result, indent=2) + '\n')
            assert not errors, ('first-hop cleanup did not stop cleanly', errors)


def run_single_node(predecessor, candidate, output, work_dir):
    # Ordinary-CI same-directory smoke; the release gate additionally runs the
    # complete upgrade_smoke.sh with attested release-profile archives.
    result = {'passed': False, 'phase': 'single-node-setup',
              'rollback_mode': 'restore_pre_upgrade_backup'}
    try:
        with tempfile.TemporaryDirectory(prefix='single-first-hop-', dir=work_dir) as temporary, ExitStack() as stack:
            data = Path(temporary) / 'data'
            environment = {'FLAPJACK_HA_S3_LOG': '0', 'FLAPJACK_SNAPSHOT_INTERVAL': '0',
                           'RAYON_NUM_THREADS': '2', 'TOKIO_WORKER_THREADS': '2'}
            def start(binary):
                engine = Engine(binary, data, environment)
                stack.callback(engine.close)
                return engine
            old = start(predecessor)
            build = api(old.base, '/internal/build-info')
            assert build['version'] == '1.0.36' and build['profile'] == 'release', build
            assert build['revision'] == 'fab7c36d041e137114d58535d8a7695b05ae8773', build
            write(old, 'settings', 'PUT', {'attributesForFaceting': ['group']})
            records = [{'objectID': 'old-a', 'title': 'persisted', 'group': 'old'},
                       {'objectID': 'old-b', 'title': 'preserved', 'group': 'old'}]
            write(old, 'batch', body={'requests': [{'action': 'addObject', 'body': r} for r in records]})
            before = view(old)
            assert_records(old, {r['objectID']: r for r in records})
            stop_gracefully(old)
            result['phase'] = 'single-node-reopen'
            new = start(candidate)
            assert view(new) == before, 'single-node upgrade changed records or settings'
            record = {'objectID': 'new-c', 'title': 'after upgrade', 'group': 'new'}
            write(new, 'batch', body={'requests': [{'action': 'addObject', 'body': record}]})
            assert_records(new, {r['objectID']: r for r in records + [record]})
            stop_gracefully(new)
            result.update(passed=True, phase='complete', records=3)
    finally:
        (Path(output) / 'single-node.json').write_text(json.dumps(result, indent=2) + '\n')
    return result


def retire_old_copy(old, build, body, result, allow_released_followup):
    log = Path(old.log.name)
    offset = log.stat().st_size
    code, raw, _ = request(old.base + '/internal/ha/indexes', 'DELETE', body)
    result['retirement_responses'] = [{'code': code, 'body': raw.decode()}]
    if code == 503:
        assert allow_released_followup and (build['version'], build['profile'], build['revision']) == (
            '1.0.36', 'release', 'fab7c36d041e137114d58535d8a7695b05ae8773'), (build, code, raw)
        assert json.loads(raw) == {'message': 'Retirement is held; an earlier remote upload cannot be proven finished', 'status': 503}, raw
        prefix = ('S3 error: HA log: Tantivy error: destination write queue drain failed for docs: '
                  'S3 error: HA log: HA pipeline generation is held: ')
        # The pinned writer can detect takeover in its idle probe or while
        # settling a pending PUT that lost the same slot. Both close this queue.
        causes = tuple('error=' + prefix + reason for reason in (
            'writer superseded by a confirmed takeover; rebuild on restart',
            'S3 error: HA log: slot occupied by takeover or different batch; stopping'))
        warnings = [line for line in log.read_bytes()[offset:].decode(errors='replace').splitlines()
                    if 'HA local removal is not settled' in line]
        assert len(warnings) == 1 and warnings[0].endswith(causes), warnings
        result['released_36_drain_followup'] = warnings[0]
        state = api(old.base, '/internal/ha/status?tenant_id=docs')
        assert state['identity'] == body['identity'] and not state['writable'], state
        # Match the controller's next pass, not a general retry policy.
        code, raw, _ = request(old.base + '/internal/ha/indexes', 'DELETE', body)
        result['retirement_responses'].append({'code': code, 'body': raw.decode()})
    assert code == 200 and json.loads(raw) == {'tenant_id': 'docs', 'status': 'removed'}, (code, raw)


def run_new_follower(predecessor, candidate, store, output, work_dir, crash):
    label = 'new-follower-crash' if crash else 'new-follower-planned'
    bucket, prefix = store.case(label)
    proxy = Proxy(store)
    engines, killed, expected = [], set(), {}
    result = {'passed': False, 'phase': 'old-writer', 'crash': crash, 'acknowledgements': []}
    environment = {**store.env(proxy), 'FLAPJACK_HA_S3_LOG': '1', 'FLAPJACK_HA_PIPELINE': '1',
        'FLAPJACK_S3_BUCKET': bucket, 'FLAPJACK_S3_REGION': store.region,
        'FLAPJACK_HA_S3_PREFIX': prefix, 'FLAPJACK_HA_INDEX_IDENTITIES': json.dumps({'docs': label}),
        'FLAPJACK_SNAPSHOT_INTERVAL': '0', 'RAYON_NUM_THREADS': '2', 'TOKIO_WORKER_THREADS': '2'}
    with tempfile.TemporaryDirectory(prefix=label + '-', dir=work_dir) as temporary:
        root = Path(temporary)
        def start(binary, path):
            engine = Engine(binary, path, environment, startup_timeout=120)
            engines.append(engine)
            return engine
        def acknowledge(engine, suffix, method='POST', body=None):
            reply = api(engine.base, '/1/indexes/docs/' + suffix, method, body)
            # Record the HTTP acknowledgement before waiting for publication; never resend.
            result['acknowledgements'].append({'path': suffix, 'method': method, 'body': body, 'reply': reply})
            if 'taskID' in reply:
                published(engine, reply['taskID'])
            return reply
        def add(engine, name, group):
            row = {'objectID': name, 'title': name, 'group': group, 'counter': 1}
            acknowledge(engine, 'batch', body={'requests': [{'action': 'addObject', 'body': row}]})
            expected[name] = row
        def parity(engine, metadata):
            actual = view(engine)
            assert actual['documents'] == expected, ('ACK ledger effects differ', expected, actual)
            assert {key: actual[key] for key in ('settings', 'rules', 'synonyms')} == metadata, actual
            query = api(engine.base, '/1/indexes/docs/query', 'POST', {
                'query': '', 'hitsPerPage': 1000, 'facets': ['group']})
            counts = {}
            for row in expected.values():
                counts[row['group']] = counts.get(row['group'], 0) + 1
            ids = [hit['objectID'] for hit in query['hits']]
            assert len(ids) == len(set(ids)) == query['nbHits'] == len(expected), query
            assert set(ids) == set(expected) and query['facets'] == {'group': counts}, query
            assert query['exhaustiveNbHits'] is True and query['exhaustiveFacetsCount'] is True, query
        try:
            old = start(predecessor, root / 'old')
            build = api(old.base, '/internal/build-info')
            assert (build['version'], build['profile'], build['revision']) == (
                '1.0.36', 'release', 'fab7c36d041e137114d58535d8a7695b05ae8773'), build
            result['old_build'] = build
            ensure_writer(old)
            acknowledge(old, 'settings', 'PUT', {'attributesForFaceting': ['group'], 'hitsPerPage': 17})
            for n in range(4):
                add(old, 'snapshot-' + str(n), 'snapshot')
            acknowledge(old, 'rules/snapshot', 'PUT', {'objectID': 'snapshot', 'consequence': {'userData': {'marker': 'snapshot'}}})
            acknowledge(old, 'synonyms/snapshot', 'PUT', {'objectID': 'snapshot', 'type': 'synonym', 'synonyms': ['old', 'legacy']})
            result['phase'] = 'old-snapshot'
            code, raw, _ = request(old.base + '/1/indexes/docs/snapshot', 'POST', {})
            assert code == 200, ('old snapshot', code, raw)
            snapshot = result['snapshot'] = json.loads(raw)
            fresh = root / 'candidate'
            assert not fresh.exists(), 'candidate must begin with an empty data root'
            result['empty_follower'] = True
            before = len(proxy.snapshot_requests)
            result['phase'] = 'empty-candidate-restore'
            new = start(candidate, fresh)
            result['candidate_build'] = api(new.base, '/internal/build-info')
            result['restored_pair'] = pair(old, new)
            downloads = [r for r in proxy.snapshot_requests[before:] if r['method'] == 'GET'
                         and r.get('status') == 200 and r['path'].split('?')[0].endswith('/' + snapshot['key'])]
            assert downloads and all(r['response_bytes'] > 0 for r in downloads), 'candidate did not fetch the old snapshot'
            result['snapshot_downloads'] = downloads
            result['phase'] = 'old-suffix'
            for n in range(4):
                add(old, 'suffix-' + str(n), 'suffix')
            acknowledge(old, 'snapshot-0/partial', body={'counter': {'_operation': 'Increment', 'value': 7}})
            expected['snapshot-0']['counter'] += 7
            acknowledge(old, 'settings', 'PUT', {'hitsPerPage': 19})
            acknowledge(old, 'rules/suffix', 'PUT', {'objectID': 'suffix', 'consequence': {'userData': {'marker': 'suffix'}}})
            acknowledge(old, 'synonyms/suffix', 'PUT', {'objectID': 'suffix', 'type': 'synonym', 'synonyms': ['new', 'modern']})
            result['followed_pair'] = pair(old, new)
            assert result['followed_pair'][0]['source_seq'] > result['restored_pair'][0]['source_seq']
            metadata = {key: value for key, value in view(old).items() if key != 'documents'}
            assert metadata['settings']['hitsPerPage'] == 19
            assert [r['objectID'] for r in metadata['rules']] == ['snapshot', 'suffix']
            assert [r['objectID'] for r in metadata['synonyms']] == ['snapshot', 'suffix']
            for engine in (old, new):
                parity(engine, metadata)
            # No graceful shutdown/fence or final follower wait in the crash variant.
            add(old, 'last-old-ack', 'suffix')
            result['phase'] = 'takeover'
            if crash:
                old.process.kill()
                assert old.process.wait(timeout=15) == -9, 'old writer was not SIGKILLed'
                killed.add(old)
                result['old_kill_exit'] = old.process.returncode
            number = result['followed_pair'][0]['promotion_number'] + 1
            result['promotion'] = api(new.base, '/internal/ha/promote', 'POST', {'tenant_id': 'docs', 'promotion_number': number})
            leader = api(new.base, '/internal/ha/status?tenant_id=docs')
            assert leader['state'] == 'writer' and leader['writable'] and leader['held'] is None, leader
            assert leader['promotion_number'] == number and leader['writer_id'] != result['followed_pair'][0]['writer_id'], leader
            parity(new, metadata)
            add(new, 'new-writer-ack', 'candidate')
            acknowledge(new, 'snapshot-0/partial', body={'counter': {'_operation': 'Increment', 'value': 11}})
            expected['snapshot-0']['counter'] += 11
            parity(new, metadata)
            result['phase'] = 'old-writer-fencing'
            if crash:
                old = start(predecessor, root / 'old')
            probe = {'requests': [{'action': 'addObject', 'body': {'objectID': 'must-refuse-old'}}]}
            code, raw, _ = request(old.base + '/1/indexes/docs/batch', 'POST', probe)
            result['old_write_response'] = {'code': code, 'body': raw.decode()}
            assert code == 503, ('old writer accepted or did not fence a valid write', code, raw)
            stale = api(old.base, '/internal/ha/status?tenant_id=docs')
            # A fenced .36 journal keeps role=writer; its runtime state is needs_rebuild.
            assert not stale['writable'] and stale['state'] in ('needs_rebuild', 'following'), stale
            result['old_fenced'] = stale
            code, raw, _ = request(old.base + '/1/indexes/docs/query', 'POST', {'query': ''})
            result['old_search_response'] = {'code': code, 'body': raw.decode()}
            assert code == 503, ('fenced old copy answered a search', code, raw)
            result['phase'] = 'old-retirement'
            retire_old_copy(old, build, {'tenant_id': 'docs', 'identity': stale['identity'], 'retire': True},
                            result, allow_released_followup=not crash)
            deadline = time.monotonic() + 15
            while request(old.base + '/internal/ha/status?tenant_id=docs')[0] != 404:
                assert time.monotonic() < deadline, 'old retirement did not complete'
                time.sleep(.02)
            assert not (root / 'old' / 'docs').exists(), 'retired old data still exists'
            assert request(old.base + '/1/indexes/docs/batch', 'POST', probe)[0] != 200
            result['old_retired'] = True
            stop_gracefully(old)
            result['phase'] = 'candidate-restart'
            stop_gracefully(new)
            new = start(candidate, fresh)
            restarted = api(new.base, '/internal/ha/status?tenant_id=docs')
            for key in ('identity', 'promotion_number', 'writer_id', 'own_writer_id'):
                assert restarted[key] == leader[key], ('restart changed leadership', key, restarted)
            assert restarted['state'] == 'writer' and restarted['writable'], restarted
            parity(new, metadata)
            add(new, 'after-restart-ack', 'candidate')
            parity(new, metadata)
            result.update(passed=True, phase='complete', records=len(expected), restart_verified=True,
                          metadata=metadata, expected_documents=expected)
            return result
        except BaseException as error:
            result['error'] = str(error)
            raise
        finally:
            errors = []
            for engine in reversed(engines):
                try:
                    if engine.process.poll() is None:
                        stop_gracefully(engine)
                    elif engine not in killed:
                        assert engine.process.returncode == 0, engine.process.returncode
                except Exception as error:
                    errors.append(str(error))
                finally:
                    engine.close()
            proxy.close()
            if errors:
                result.update(passed=False, cleanup_errors=errors)
            for log in root.glob('*.log'):
                lines = log.read_text(errors='replace').splitlines()
                # Status polls can displace the error that caused a held retirement.
                diagnostics = [line for line in lines if ' WARN ' in line or ' ERROR ' in line or line.startswith('Error:')]
                (output / (label + '-' + log.name)).write_text('\n'.join(diagnostics[-100:] + lines[-100:]) + '\n')
            (output / (label + '.json')).write_text(json.dumps(result, indent=2) + '\n')
            assert not errors, ('new-follower cleanup failed', errors)


def run_first_hop(predecessor, candidate, store, output, work_dir):
    output = Path(output)
    results = {'single_node': run_single_node(predecessor, candidate, output, work_dir)}
    for tail in (False, True):
        started = time.monotonic()
        result = run_case(predecessor, candidate, store, output, work_dir, tail)
        result['seconds'] = time.monotonic() - started
        results['unconfirmed_suffix' if tail else 'acknowledged_prefix'] = result
    failures = []
    for crash in (False, True):
        label = 'new-follower-crash' if crash else 'new-follower-planned'
        try:
            results[label] = run_new_follower(predecessor, candidate, store, output, work_dir, crash)
        except Exception as error:
            failures.append((label, str(error)))
    assert not failures, ('new follower qualification failed', failures)
    return {'passed': all(row['passed'] for row in results.values()), 'cases': results}
