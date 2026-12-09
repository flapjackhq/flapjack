// Stock SDK against the real local Axum task route, with default timeouts/polling.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { runOperations } from './operations.mjs';

const [base, sdk, success, failure, failedMove] = process.argv.slice(2);
const url = new URL(base);
assert.equal(url.hostname, '127.0.0.1');
const { algoliasearch } = createRequire(sdk)('algoliasearch');
const host = { url: url.host, protocol: 'http', accept: 'readWrite' };
const client = algoliasearch('fixture', 'fixture', { hosts: [host, { ...host }] });
const calls = [];
const send = client.transporter.requester.send.bind(client.transporter.requester);
client.transporter.requester.send = async request => {
  const result = await send(request);
  calls.push({ path: new URL(request.url).pathname, status: result.status });
  return result;
};

try {
  const published = () => client.waitForTask({ indexName: 'a_b', taskID: Number(success) });
  assert.equal((await published()).status, 'published');
  await assert.rejects(
    client.waitForTask({ indexName: 'a_b', taskID: Number(failure) }),
    error => error.name === 'ApiError' && error.status === 400 && error.message === 'The task failed.',
  );
  assert.equal(
    calls.filter(call => call.path.endsWith('/task/' + failure)).length,
    1,
    'a failed task must not retry a second host',
  );
  await assert.rejects(
    client.waitForTask({ indexName: 'missing', taskID: Number(failedMove) }),
    error => error.name === 'ApiError' && error.status === 400 && error.message === 'The move failed.',
  );
  assert.equal(calls.filter(call => call.path.endsWith('/task/' + failedMove)).length, 1);
  assert.equal((await published()).status, 'published');
  assert.equal(calls.length, 4);
  console.log(JSON.stringify({ published: 2, failed: 2, calls }));
  const legacy = createRequire(sdk)('algoliasearch-v4')('fixture', 'fixture', {
    hosts: [{ url: url.host, protocol: 'http' }, { url: url.host, protocol: 'http' }],
  });
  const legacyCalls = [];
  const legacySend = legacy.transporter.requester.send.bind(legacy.transporter.requester);
  legacy.transporter.requester.send = async request => {
    const result = await legacySend(request);
    legacyCalls.push({ path: new URL(request.url).pathname, status: result.status });
    return result;
  };
  try {
    await legacy.initIndex('a_b').waitTask(Number(success));
    await assert.rejects(legacy.initIndex('a_b').waitTask(Number(failure)),
      error => error.status === 400 && error.message === 'The task failed.');
    await assert.rejects(legacy.initIndex('missing').waitTask(Number(failedMove)),
      error => error.status === 400 && error.message === 'The move failed.');
    await legacy.initIndex('a_b').waitTask(Number(success));
    assert.deepEqual(legacyCalls.map(call => call.status), [200, 400, 400, 200]);
    console.log(JSON.stringify({ version: 4, published: 2, failed: 2, calls: legacyCalls }));
  } finally { await legacy.destroy?.(); }
  await runOperations(base, sdk);
} finally {
  await client.destroy?.();
}
