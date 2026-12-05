// Real SDK transport and task publication; no engine or provider is involved.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const root = await mkdtemp(join(tmpdir(), 'large-ha-client-'));
const fixture = process.argv[2] ?? 'T';
const mode = process.argv[3] ?? 'overwrite';
const expectedBytes = { T: 2048, L: 97280 }[fixture];
assert.ok(expectedBytes, 'known production-shaped fixture');
const stop = join(root, 'stop');
const requests = [], errors = [];
const server = createServer(async (request, response) => {
  try {
    assert.ok(requests.length < 3, 'bounded fixture request budget');
    const parts = [];
    let bytes = 0;
    for await (const part of request) {
      bytes += part.length;
      assert.ok(bytes <= 131072, 'bounded fixture body');
      parts.push(part);
    }
    const path = new URL(request.url, 'http://127.0.0.1').pathname;
    const body = bytes ? JSON.parse(Buffer.concat(parts).toString()) : null;
    requests.push({ method: request.method, path, body });
    if (request.method === 'PUT' && path === '/1/indexes/docs/settings') {
      assert.deepEqual(body, { searchableAttributes: ['title', 'description', 'details'], attributesForFaceting: ['brand', 'department'] });
      response.writeHead(200, { 'content-type': 'application/json', connection: 'close' });
      response.end(JSON.stringify({ taskID: 1 }));
    } else if (request.method === 'GET' && path === '/1/indexes/docs/settings') {
      response.writeHead(200, { 'content-type': 'application/json', connection: 'close' });
      response.end(JSON.stringify({ searchableAttributes: ['title', 'description', 'details'], attributesForFaceting: ['brand', 'department'] }));
    } else if (request.method === 'POST' && path === '/1/indexes/docs/batch') {
      assert.equal(body.requests.length, 1);
      const record = body.requests[0].body;
      assert.equal(Buffer.byteLength(JSON.stringify(record)), expectedBytes);
      for (const name of ['title', 'description', 'details', 'brand', 'department']) {
        assert.equal(typeof record[name], 'string', name);
      }
      response.writeHead(200, { 'content-type': 'application/json', connection: 'close' });
      response.end(JSON.stringify({ taskID: 1 }));
    } else {
      assert.equal(request.method, 'GET');
      assert.equal(path, '/1/indexes/docs/task/1');
      await writeFile(stop, '');
      response.writeHead(200, { 'content-type': 'application/json', connection: 'close' });
      response.end(JSON.stringify({ status: 'published', taskID: 1 }));
    }
  } catch (error) {
    errors.push(error.message);
    await writeFile(stop, '');
    response.writeHead(400, { 'content-type': 'application/json', connection: 'close' });
    response.end(JSON.stringify({ message: 'controlled fixture refusal', status: 400 }));
  }
});
let child, timer;
try {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const config = { mode, hosts: [`http://127.0.0.1:${server.address().port}`],
    workers: 1, records: 1, vectors: false, fixture, result: join(root, 'sdk.json'), stop };
  await writeFile(join(root, 'config.json'), JSON.stringify(config));
  child = spawn(process.execPath, [new URL('./gate_client.mjs', import.meta.url).pathname,
    join(root, 'config.json')], { stdio: ['ignore', 'pipe', 'pipe'] });
  let stderr = '';
  child.stdout.resume();
  child.stderr.on('data', data => { stderr = (stderr + data).slice(-4000); });
  timer = setTimeout(() => child.kill('SIGKILL'), 10000);
  const [code] = await once(child, 'close');
  assert.equal(code, 0, stderr);
  assert.deepEqual(errors, []);
  const result = JSON.parse(await readFile(join(root, 'sdk.json')));
  assert.deepEqual(result.errors, []);
  if (mode === 'configure') {
    assert.deepEqual(requests.map(row => row.path), ['/1/indexes/docs/settings', '/1/indexes/docs/task/1', '/1/indexes/docs/settings']);
  } else {
    assert.equal(result.acks.length, 1);
    assert.equal(result.acks[0].taskID, 1);
    assert.deepEqual(requests.map(row => row.path), ['/1/indexes/docs/batch', '/1/indexes/docs/task/1']);
    assert.equal(requests[0].body.requests[0].body.objectID, 'large-000000000');
  }
  console.log('PASS: pinned SDK worker waits for its acknowledged task');
} finally {
  clearTimeout(timer);
  if (child && child.exitCode === null) child.kill('SIGKILL');
  server.closeAllConnections();
  await new Promise(resolve => server.close(resolve));
  await rm(root, { recursive: true, force: true });
}
