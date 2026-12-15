"""Same-store, same-directory handoff; no promotion or repair after restart."""
import json
from pathlib import Path
import tempfile
import time
import uuid

from step1_probe import Engine, api, ensure_writer, request


def run_directions(initial, forward, reverse, *, rollback_mode='binary_reactivate_same_data'):
    if rollback_mode not in ('binary_reactivate_same_data', 'restore_pre_upgrade_backup'):
        raise ValueError('unsupported rollback mode')
    state, results = initial, {}
    for name, leg in (('forward', forward), ('reverse', reverse)):
        if name == 'reverse' and rollback_mode == 'restore_pre_upgrade_backup':
            results[name] = {'measured': False, 'skipped': True,
                             'reason': 'HOLD and restore; no same-data binary rollback claimed'}
            continue
        started = time.monotonic()
        try:
            state = leg(state)
            results[name] = {'passed': True}
        except Exception as error:
            results[name] = {'passed': False, 'error': str(error)}
        results[name].update(measured=True, seconds=time.monotonic() - started)
    return results


def assert_states(writer, follower):
    assert writer['held'] is None and writer['role'] == 'writer' and writer['writable'], writer
    assert follower['held'] is None and follower['role'] == 'follower' and not follower['writable'], follower
    for field in ('last_applied_slot', 'source_seq', 'promotion_number', 'writer_id'):
        assert follower[field] == writer[field], (field, writer, follower)
    assert follower['end_confirmed_at_ms'] is not None, follower


def published(engine, task):
    deadline = time.monotonic() + 120
    while True:
        state = api(engine.base, f'/1/indexes/docs/task/{task}')
        if state['status'] == 'published':
            return
        assert time.monotonic() < deadline, ('task did not publish', state)
        time.sleep(.05)


def write(engine, suffix, method='POST', body=None):
    result = api(engine.base, '/1/indexes/docs/' + suffix, method, body)
    if 'taskID' in result:
        published(engine, result['taskID'])
    return result


def configure_vectors(engine):
    status, raw, _ = request(engine.base + '/1/indexes/docs/settings', 'PUT', {
        'embedders': {'default': {'source': 'userProvided', 'dimensions': 3}}})
    result = json.loads(raw)
    if status == 409 and result.get('message') == 'This operation is not available on a high-availability index':
        return False
    assert status == 200, ('predecessor vector settings', status, result)
    published(engine, result['taskID'])
    return True


def replace_all_objects(engine, records):
    # The cell's production HA replacement, owned by internal/engine/ha_replace.go
    # and internal/indexreplacement/ha_copy_replace.go: stage rows, then commit
    # the same UUID and exact part count. No stopped-tree or fault-only seam.
    identity = str(uuid.uuid4())
    for body in ({'tenant_id':'docs', 'id':identity, 'part':0, 'records':records},
                 {'tenant_id':'docs', 'id':identity, 'parts':1}):
        result = api(engine.base, '/internal/ha/replace', 'POST', body)
        published(engine, result['taskID'])


def view(engine):
    result = api(engine.base, '/1/indexes/docs/query', 'POST', {
        'query': '', 'hitsPerPage': 1000, 'attributesToHighlight': [], 'attributesToSnippet': []})
    documents = {hit['objectID']: {key: value for key, value in hit.items()
                 if key not in ('_highlightResult', '_snippetResult')}
                 for hit in result['hits']}
    assert len(documents) == result['nbHits'], 'readback truncated or duplicated records'
    return {
        'documents': documents,
        'settings': api(engine.base, '/1/indexes/docs/settings'),
        'rules': sorted(api(engine.base, '/1/indexes/docs/rules/search', 'POST', {'hitsPerPage': 1000})['hits'], key=lambda row: row['objectID']),
        'synonyms': sorted(api(engine.base, '/1/indexes/docs/synonyms/search', 'POST', {'hitsPerPage': 1000})['hits'], key=lambda row: row['objectID']),
    }


def vector_hit(engine):
    # looking-similar uses the supplied seed vector without generating an
    # embedding. Distinct titles prevent a missing vector using text fallback.
    semantic = api(engine.base, '/1/indexes/*/recommendations', 'POST', {'requests': [{
        'indexName': 'docs', 'model': 'looking-similar', 'objectID': 'probe',
        'maxRecommendations': 1, 'threshold': 90}]})
    hits = semantic['results'][0]['hits']
    assert hits and hits[0]['objectID'] == 'vector' and hits[0]['_score'] >= 90, semantic
    return hits[0]


def caught_up(writer, follower):
    deadline = time.monotonic() + 120
    while True:
        states = [api(engine.base, '/internal/ha/status?tenant_id=docs') for engine in (writer, follower)]
        assert not any(state['held'] for state in states), states
        try:
            assert_states(*states)
            return states
        except AssertionError:
            assert time.monotonic() < deadline, ('writer not writable or follower not at log end', states)
            time.sleep(.1)


def assert_records(engine, expected):
    actual = view(engine)['documents']
    assert set(actual) == set(expected), ('record membership differs', expected, actual)
    for identity, fields in expected.items():
        for name, value in fields.items():
            assert actual[identity].get(name) == value, (identity, name, value, actual[identity])


def stop_gracefully(engine):
    engine.process.terminate()
    code = engine.process.wait(timeout=60)
    assert code == 0, ('engine did not stop gracefully', code)
    engine.close()


def run_handoff(predecessor, candidate, store, output, work_dir, *, rollback_mode='binary_reactivate_same_data'):
    # State uses HTTP requests the production cell sends to the running
    # predecessor. Never edit its tree or use a fault-injection hook.
    output = Path(output)
    receipt = {'passed': False, 'phase': 'setup', 'operations': [], 'rollback_mode': rollback_mode,
               'forward': {'passed': False, 'measured': False, 'error': 'predecessor setup did not complete'},
               'reverse': {'passed': False, 'measured': False, 'error': 'predecessor setup did not complete'}}
    engines = []
    bucket, prefix = store.case('predecessor-handoff')
    environment = {**store.env(), 'FLAPJACK_S3_BUCKET': bucket,
        'FLAPJACK_S3_REGION': store.region, 'FLAPJACK_HA_S3_PREFIX': prefix,
        'FLAPJACK_HA_INDEX_IDENTITIES': json.dumps({'docs': 'handoff-docs'}),
        'FLAPJACK_SNAPSHOT_INTERVAL': '0', 'RAYON_NUM_THREADS': '2',
        'TOKIO_WORKER_THREADS': '2', 'RUST_LOG': 'warn,flapjack_http::ha_log=info'}
    with tempfile.TemporaryDirectory(prefix='ha-handoff-', dir=work_dir) as temporary:
        root = Path(temporary)
        def start(binary, folder):
            engine = Engine(binary, root / folder, {**environment, 'FLAPJACK_HA_S3_LOG': '1'})
            engines.append(engine)
            return engine
        def batch(engine, rows):
            return write(engine, 'batch', body={'requests': rows})
        def add(engine, records):
            return batch(engine, [{'action': 'addObject', 'body': row} for row in records])
        try:
            writer = start(predecessor, 'writer')
            ensure_writer(writer)
            receipt['phase'] = 'predecessor_public_settings'
            vectors = configure_vectors(writer)
            receipt['vectors'] = 'reachable' if vectors else 'not reachable on this predecessor'
            api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
            follower = start(predecessor, 'follower')
            receipt['phase'] = 'predecessor_operations'
            add(writer, [{'objectID': 'keep', 'title': 'original', 'counter': 1},
                         {'objectID': 'delete', 'title': 'remove'},
                         {'objectID': 'delete-by', 'title': 'remove', 'group': 'remove'}])
            receipt['operations'].append('add')
            write(writer, 'keep/partial', body={'counter': {'_operation': 'Increment', 'value': 2}})
            assert_records(writer, {'keep': {'counter': 3}, 'delete': {}, 'delete-by': {}})
            receipt['operations'].append('partial_update')
            batch(writer, [{'action': 'deleteObject', 'body': {'objectID': 'delete'}}])
            write(writer, 'settings', 'PUT', {'attributesForFaceting': ['filterOnly(group)'], 'hitsPerPage': 17})
            write(writer, 'deleteByQuery', body={'filters': 'group:remove'})
            assert_records(writer, {'keep': {'counter': 3}})
            receipt['operations'] += ['delete', 'settings', 'delete_by_query']
            replacement = [{'objectID': 'keep', 'title': 'replacement', 'counter': 4},
                           {'objectID': 'record', 'title': 'persisted'}]
            if vectors:
                replacement[0]['_vectors'] = {'default': [0., 1., 0.]}
                replacement[1] = {'objectID': 'vector', 'title': 'semantic', '_vectors': {'default': [.99, .01, 0.]}}
                replacement.append({'objectID': 'probe', 'title': 'anchor', '_vectors': {'default': [1., 0., 0.]}})
            replace_all_objects(writer, replacement)
            receipt['operations'].append('replaceAllObjects')
            if vectors:
                receipt['operations'].append('vector')
            write(writer, 'rules/handoff', 'PUT', {'objectID': 'handoff', 'consequence': {'userData': {'marker': 'handoff'}}})
            write(writer, 'synonyms/handoff', 'PUT', {'objectID': 'handoff', 'type': 'synonym', 'synonyms': ['oak', 'tree']})
            receipt['operations'] += ['rule', 'synonym']
            expected_records = {row['objectID']: {key:value for key,value in row.items()
                                if key not in ('objectID','_vectors')} for row in replacement}
            assert_records(writer, expected_records)
            caught_up(writer, follower)
            snapshot = api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
            # Keep a real settings/document log tail beyond the snapshot too.
            write(writer, 'settings', 'PUT', {'hitsPerPage': 19})
            add(writer, [replacement[1]])
            before = caught_up(writer, follower)
            expected = view(writer)
            assert view(follower) == expected, 'predecessor follower differs'
            assert expected['settings']['hitsPerPage'] == 19
            assert [row['objectID'] for row in expected['rules']] == ['handoff']
            assert [row['objectID'] for row in expected['synonyms']] == ['handoff']
            expected_vector = vector_hit(writer) if vectors else None
            if vectors:
                assert vector_hit(follower) == expected_vector, 'predecessor vector readback differs'
            receipt.update(snapshot=snapshot, predecessor_states=before, expected=expected,
                           expected_vector=expected_vector)
            receipt['phase'] = 'graceful_predecessor_stop'
            stop_gracefully(follower)
            stop_gracefully(writer)
            def restart_leg(binary, label, state):
                previous_states, expected_view, records = state
                records = dict(records)
                first = len(engines)
                try:
                    receipt['phase'] = label + '_start'
                    # Both directions use the same folders and bucket/prefix;
                    # neither may promote, change settings or repair state.
                    writer = start(binary, 'writer')
                    follower = start(binary, 'follower')
                    receipt['phase'] = label + '_readback'
                    after = caught_up(writer, follower)
                    for previous, current in zip(previous_states, after):
                        for field in ('identity', 'promotion_number', 'writer_id', 'own_writer_id', 'last_applied_slot', 'source_seq'):
                            assert previous[field] == current[field], (field, previous, current)
                    for engine in (writer, follower):
                        assert view(engine) == expected_view, label + ' changed records or metadata'
                        if vectors:
                            assert vector_hit(engine) == expected_vector, label + ' changed the stored-vector result'
                    receipt['phase'] = label + '_new_write'
                    identity = 'after' if label == 'forward' else 'rolled-back'
                    title = label + ' accepted'
                    record = {'objectID': identity, 'title': title}
                    if vectors:
                        record['_vectors'] = {'default': [0., 0., 1.]}
                    add(writer, [record])
                    records[identity] = {'title': title}
                    states = caught_up(writer, follower)
                    for engine in (writer, follower):
                        assert_records(engine, records)
                    current_view = view(writer)
                    assert current_view == view(follower), label + ' acknowledged write did not converge'
                    receipt[label + '_states'] = states
                    return states, current_view, records
                finally:
                    shutdown_errors = []
                    for engine in reversed(engines[first:]):
                        try:
                            if engine.process.poll() is None:
                                stop_gracefully(engine)
                            else:
                                assert engine.process.returncode == 0, ('engine exited unexpectedly', engine.process.returncode)
                        except Exception as error:
                            shutdown_errors.append(str(error))
                        finally:
                            engine.close()
                    assert not shutdown_errors, ('engines did not stop gracefully', shutdown_errors)

            receipt.update(run_directions((before, expected, expected_records),
                lambda state: restart_leg(candidate, 'forward', state),
                lambda state: restart_leg(predecessor, 'reverse', state), rollback_mode=rollback_mode))
            receipt.update(passed=receipt['forward']['passed'] and
                           (receipt['reverse'].get('skipped', False) or receipt['reverse']['passed']),
                           phase='complete', same_directories=True, same_object_store=True)
            assert receipt['passed'], {name: receipt[name] for name in ('forward', 'reverse')}
            return receipt
        except BaseException as error:
            receipt['error'] = str(error)
            raise
        finally:
            for engine in reversed(engines):
                engine.close()
            for path in root.glob('*.log'):
                with path.open('rb') as source:
                    source.seek(max(0, path.stat().st_size - 2 * 1024 * 1024))
                    (output / path.name).write_bytes(source.read())
            (output / 'handoff.json').write_text(json.dumps(receipt, indent=2) + '\n')
