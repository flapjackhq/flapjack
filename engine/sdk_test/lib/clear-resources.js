import assert from 'node:assert/strict';

// Algolia clearObjects removes records, preserving the index's configuration.
export async function assertClearPreservesResources(client, indexName, wait) {
  const apply = async (request) => {
    const response = await request;
    for (const task of Array.isArray(response) ? response : [response]) {
      await wait(indexName, task.taskID);
    }
  };
  await apply(client.setSettings({ indexName, indexSettings: { searchableAttributes: ['name'] } }));
  await apply(client.saveObjects({ indexName, objects: [{ objectID: 'old', name: 'cobalt' }] }));
  await apply(client.saveSynonym({ indexName, objectID: 'kept-synonym', synonymHit: {
    objectID: 'kept-synonym', type: 'synonym', synonyms: ['cobalt', 'azure'],
  } }));
  await apply(client.saveRule({ indexName, objectID: 'kept-rule', rule: {
    objectID: 'kept-rule', conditions: [{ pattern: 'cobalt', anchoring: 'is' }],
    consequence: { params: { query: 'azure' } }, enabled: true,
  } }));
  const read = async () => ({
    settings: (await client.getSettings({ indexName })).searchableAttributes,
    synonym: await client.getSynonym({ indexName, objectID: 'kept-synonym' }),
    rule: await client.getRule({ indexName, objectID: 'kept-rule' }),
  });
  const before = await read();
  await apply(client.clearObjects({ indexName }));
  const after = await read();
  assert.deepEqual(after, before, 'clear must preserve settings, rules and synonyms');
  assert.equal((await client.searchSingleIndex({ indexName, searchParams: { query: '' } })).nbHits, 0);
  await apply(client.saveObjects({ indexName, objects: [{ objectID: 'new', name: 'cobalt' }] }));
  const search = await client.searchSingleIndex({ indexName, searchParams: { query: 'azure' } });
  assert.deepEqual(search.hits.map(hit => hit.objectID), ['new'], 'retained synonym must still execute');
  return { before, after, emptyAfterClear: true, synonymSearch: ['new'] };
}
