import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

// Real package helpers, default timeouts and polling. All fixtures are local.
export async function runOperations(base, sdk) {
  const url = new URL(base);
  assert.equal(url.hostname, '127.0.0.1');
  const require = createRequire(sdk);
  const v4 = require('algoliasearch-v4')('fixture', 'fixture', {
    hosts: [{ url: url.host, protocol: 'http' }],
  });
  const v5 = require('algoliasearch').algoliasearch('fixture', 'fixture', {
    hosts: [{ url: url.host, protocol: 'http', accept: 'readWrite' }],
  });
  const results = [];
  const failures = [];
  const waits = [];
  let phase = '';
  for (const [version, client] of [[4, v4], [5, v5]]) {
    const send = client.transporter.requester.send.bind(client.transporter.requester);
    client.transporter.requester.send = async request => {
      const response = await send(request);
      const path = new URL(request.url).pathname;
      if (path.includes('/task/')) waits.push({ version, phase, path, status: response.status });
      return response;
    };
  }
  try {
    for (const version of [4, 5]) {
      for (const operation of ['copy', 'move', 'replace']) {
        phase = `${version}/${operation}`;
        const source = `fj-sdk-${version}-${operation}-source`;
        const destination = `fj-sdk-${version}-${operation}-dest`;
        try {
          if (version === 4) {
            const index = v4.initIndex(source);
            await index.saveObjects([{ objectID: 'old', value: 'original' }]).wait();
            if (operation === 'replace') {
              await index.replaceAllObjects([{ objectID: 'new', value: 'replacement' }], { safe: true }).wait();
              assert.deepEqual((await index.search('')).hits.map(hit => hit.objectID), ['new']);
            } else {
              await v4[operation === 'copy' ? 'copyIndex' : 'moveIndex'](source, destination).wait();
              assert.equal((await v4.initIndex(destination).getObject('old')).value, 'original');
            }
          } else {
            await v5.saveObjects({ indexName: source, objects: [{ objectID: 'old', value: 'original' }], waitForTasks: true });
            if (operation === 'replace') {
              await v5.replaceAllObjects({ indexName: source, objects: [{ objectID: 'new', value: 'replacement' }] });
              const response = await v5.searchSingleIndex({ indexName: source, searchParams: { query: '' } });
              assert.deepEqual(response.hits.map(hit => hit.objectID), ['new']);
            } else {
              // v5 exposes operationIndex, not the v4 copyIndex/moveIndex names.
              const receipt = await v5.operationIndex({ indexName: source, operationIndexParams: { operation, destination } });
              await v5.waitForTask({ indexName: operation === 'copy' ? destination : source, taskID: receipt.taskID });
              assert.equal((await v5.getObject({ indexName: destination, objectID: 'old' })).value, 'original');
            }
          }
          results.push({ version, operation, passed: true });
        } catch (error) {
          failures.push(`${phase}: ${error.name}: ${error.message}`);
          results.push({ version, operation, passed: false, status: error.status });
        }
      }
    }
  } finally {
    phase = 'cleanup';
    const indexes = await v5.listIndices();
    for (const { name } of indexes.items.filter(item => item.name.startsWith('fj-sdk-'))) {
      const deleted = await v5.deleteIndex({ indexName: name });
      await v5.waitForTask({ indexName: name, taskID: deleted.taskID });
    }
    assert.equal((await v5.listIndices()).items.filter(item => item.name.startsWith('fj-sdk-')).length, 0);
    await v4.destroy?.();
    await v5.destroy?.();
  }
  const report = JSON.stringify({ operations: results, waits, cleanup: true });
  console.log(report);
  if (failures.length) console.error(report);
  assert.deepEqual(failures, [], 'all six stock-client operations must complete');
}
