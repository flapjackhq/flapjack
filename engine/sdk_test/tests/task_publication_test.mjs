import assert from 'node:assert/strict';
import test from 'node:test';
import * as helpers from '../lib/test-helpers.js';

test('publication waits for the original task instead of accepting admission', async () => {
  const calls = [];
  let published = false;
  let complete = false;
  const client = { getTask: async (request) => {
    calls.push(request);
    return { status: published ? 'published' : 'notPublished' };
  } };
  const waiting = helpers.waitForTaskPublication(client, 'original-index', 123).then(() => {
    complete = true;
  });
  await new Promise(setImmediate);
  assert.equal(complete, false);
  published = true;
  await waiting;
  assert.ok(calls.length >= 2);
  assert.ok(calls.every(request => request.indexName === 'original-index' && request.taskID === 123));
});

test('task HTTP errors fail immediately without retrying them', async () => {
  let calls = 0;
  const client = { getTask: async () => { calls++; throw new Error('durable rebuild failed'); } };
  await assert.rejects(helpers.waitForTaskPublication(client, 'index', 123), /durable rebuild failed/);
  assert.equal(calls, 1);
});

test('failed or unknown task states cannot count as publication', async () => {
  for (const status of ['failed', 'unknown']) {
    await assert.rejects(helpers.waitForTaskPublication({ getTask: async () => ({ status }) }, 'index', 123), /Unexpected task status/);
  }
});

test('a task that never publishes fails at its bounded deadline', async () => {
  await assert.rejects(helpers.waitForTaskPublication({ getTask: async () => ({ status: 'notPublished' }) }, 'index', 123, 1), /publication deadline/);
});

test('a late published response cannot pass the deadline', async () => {
  const client = { getTask: async () => {
    await new Promise(resolve => setTimeout(resolve, 10));
    return { status: 'published' };
  } };
  await assert.rejects(helpers.waitForTaskPublication(client, 'index', 123, 1), /publication deadline/);
});

test('missing admission task IDs are refused before polling', async () => {
  const client = { getTask: async () => assert.fail('must not poll an undefined task') };
  await assert.rejects(helpers.waitForTaskPublication(client, 'index', undefined), /Missing taskID/);
});
