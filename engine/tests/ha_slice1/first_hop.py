"""Published36 -> capable candidate, same root and fence; no reverse hop."""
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


def run_first_hop(predecessor, candidate, store, output, work_dir):
    output = Path(output)
    results = {'single_node': run_single_node(predecessor, candidate, output, work_dir)}
    for tail in (False, True):
        started = time.monotonic()
        result = run_case(predecessor, candidate, store, output, work_dir, tail)
        result['seconds'] = time.monotonic() - started
        results['unconfirmed_suffix' if tail else 'acknowledged_prefix'] = result
    return {'passed': all(row['passed'] for row in results.values()), 'cases': results}
