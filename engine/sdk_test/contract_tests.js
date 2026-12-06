import { assertClearPreservesResources } from './lib/clear-resources.js';
import { createFlapjackClient, FLAPJACK_ADMIN_KEY, FLAPJACK_URL } from './lib/flapjack-client.js';
import {
  createTestRunner,
  bindClientHelpers,
} from './lib/test-helpers.js';

const client = createFlapjackClient();

const TEST_INDEX = 'contract_test_' + Date.now();
const BROWSE_TEST_INDEX = `${TEST_INDEX}_browse`;
const { test, runAllTests } = createTestRunner();
const {
  waitForSearch,
  waitForObject,
  waitForIndexMissing,
  cleanupIndexes,
  waitForTaskPublication,
} = bindClientHelpers(client);

async function setSettingsAndWait(params) {
  const result = await client.setSettings(params);
  await waitForTaskPublication(params.indexName, result.taskID);
  return result;
}

async function cleanup() {
  await cleanupIndexes([TEST_INDEX, BROWSE_TEST_INDEX]);
}

async function waitForIndexing(indexName, expectedCount, maxWaitMs = 5000) {
  const result = await waitForSearch(
    indexName,
    { query: '', hitsPerPage: 1 },
    (searchResult) => searchResult.nbHits === expectedCount,
    maxWaitMs
  );
  if (!result) {
    throw new Error(`Timed out waiting for ${indexName} to contain exactly ${expectedCount} hits`);
  }
}

// https://www.algolia.com/doc/rest-api/search/save-object
// The documented POST examples supply objectID in the body.
test('saveObject preserves body objectID and replaces the same record', async () => {
  const indexName = `${TEST_INDEX}_body_id`;
  try {
    for (const name of ['first', 'updated']) {
      const saved = await client.saveObject({ indexName, body: { objectID: 'supplied-id', name } });
      if (saved.objectID !== 'supplied-id') throw new Error(`Replaced supplied ID with ${saved.objectID}`);
      await client.waitForTask({ indexName, taskID: saved.taskID });
    }
    const record = await client.getObject({ indexName, objectID: 'supplied-id' });
    const result = await client.searchSingleIndex({ indexName, searchParams: { query: '' } });
    if (record.name !== 'updated' || result.nbHits !== 1) throw new Error('saveObject did not replace one record');
    const saved = await client.saveObject({ indexName, body: { name: 'auto' } });
    const retry = await client.saveObject({ indexName, body: { name: 'auto' } });
    if (!saved.objectID || saved.objectID !== retry.objectID) throw new Error('ID-less retry must retain a stable generated ID');
  } finally {
    await cleanupIndexes([indexName]);
  }
});

test('clearObjects preserves rules, synonyms and settings', async () => {
  const indexName = `${TEST_INDEX}_clear_resources`;
  try {
    await assertClearPreservesResources(client, indexName, waitForTaskPublication);
  } finally {
    await cleanupIndexes([indexName]);
  }
});

test('POST /1/indexes/{indexName}/batch - addObject', async () => {
  await client.saveObjects({
    indexName: TEST_INDEX,
    objects: [
      { objectID: '1', name: 'Product 1', price: 100 },
      { objectID: '2', name: 'Product 2', price: 200 }
    ]
  });
  
  await waitForIndexing(TEST_INDEX, 2);
  
  const result = await client.search({
    requests: [{ indexName: TEST_INDEX, query: '' }]
  });
  
  if (result.results[0].nbHits !== 2) {
    throw new Error(`Expected 2 hits, got ${result.results[0].nbHits}`);
  }
});

test('POST /1/indexes/{indexName}/batch - updateObject', async () => {
  await client.saveObjects({
    indexName: TEST_INDEX,
    objects: [{ objectID: '1', name: 'Updated Product', price: 150 }]
  });

  const obj = await waitForObject(
    TEST_INDEX,
    '1',
    (candidate) => candidate.name === 'Updated Product' && candidate.price === 150,
  );
  if (!obj) {
    throw new Error('Timed out waiting for updated object state');
  }
  if (obj.name !== 'Updated Product') {
    throw new Error(`Expected 'Updated Product', got '${obj.name}'`);
  }
});

test('POST /1/indexes/{indexName}/batch - partialUpdateObject', async () => {
  await client.partialUpdateObjects({
    indexName: TEST_INDEX,
    objects: [{ objectID: '1', price: 175 }]
  });
  
  const obj = await waitForObject(
    TEST_INDEX,
    '1',
    (candidate) => candidate.price === 175 && candidate.name === 'Updated Product',
  );
  if (!obj) {
    throw new Error('Timed out waiting for partial update state');
  }
  if (obj.price !== 175) {
    throw new Error(`Expected price 175, got ${obj.price}`);
  }
  if (obj.name !== 'Updated Product') {
    throw new Error(`Partial update overwrote name: ${obj.name}`);
  }
});

test('POST /1/indexes/{indexName}/batch - partialUpdateObject with createIfNotExists=false', async () => {
  try {
    await client.partialUpdateObjects({
      indexName: TEST_INDEX,
      objects: [{ objectID: '999', name: 'Should Not Create' }],
      createIfNotExists: false
    });
    
    await waitForIndexing(TEST_INDEX, 2);
    
    try {
      await client.getObject({ indexName: TEST_INDEX, objectID: '999' });
      throw new Error('Object should not have been created');
    } catch (e) {
      if (e.status !== 404) throw e;
    }
  } catch (e) {
    if (e.message.includes('should not have been created')) throw e;
  }
});

test('POST /1/indexes/{indexName}/batch - deleteObject', async () => {
  await client.deleteObjects({
    indexName: TEST_INDEX,
    objectIDs: ['2']
  });
  
  await waitForIndexing(TEST_INDEX, 1);
  
  const result = await client.search({
    requests: [{ indexName: TEST_INDEX, query: '' }]
  });
  
  if (result.results[0].nbHits !== 1) {
    throw new Error(`Expected 1 hit after delete, got ${result.results[0].nbHits}`);
  }
});

test('GET /1/indexes/{indexName}/{objectID}', async () => {
  const obj = await client.getObject({ indexName: TEST_INDEX, objectID: '1' });
  if (!obj.objectID) {
    throw new Error('Missing objectID in response');
  }
  if (!obj.name) {
    throw new Error('Missing name field');
  }
});

test('GET /1/indexes/{indexName}/{objectID} - 404 for missing object', async () => {
  try {
    await client.getObject({ indexName: TEST_INDEX, objectID: 'nonexistent' });
    throw new Error('Should have thrown 404');
  } catch (e) {
    if (e.status !== 404) {
      throw new Error(`Expected 404, got ${e.status}`);
    }
  }
});

test('PUT /1/indexes/{indexName}/{objectID}', async () => {
  await fetch(`${FLAPJACK_URL}/1/indexes/${TEST_INDEX}/3`, {
    method: 'PUT',
    headers: {
      'Content-Type': 'application/json',
      'x-algolia-api-key': FLAPJACK_ADMIN_KEY,
      'x-algolia-application-id': 'flapjack'
    },
    body: JSON.stringify({ name: 'Product 3', category: 'test' })
  });
  
  await waitForIndexing(TEST_INDEX, 2);
  
  const obj = await client.getObject({ indexName: TEST_INDEX, objectID: '3' });
  if (obj.category !== 'test') {
    throw new Error(`Expected category 'test', got '${obj.category}'`);
  }
});

test('DELETE /1/indexes/{indexName}/{objectID}', async () => {
  await client.deleteObject({ indexName: TEST_INDEX, objectID: '3' });
  
  await waitForIndexing(TEST_INDEX, 1);
  
  try {
    await client.getObject({ indexName: TEST_INDEX, objectID: '3' });
    throw new Error('Object should have been deleted');
  } catch (e) {
    if (e.status !== 404) throw e;
  }
});

test('POST /1/indexes/{indexName}/query - text search', async () => {
  await client.saveObjects({
    indexName: TEST_INDEX,
    objects: [
      { objectID: '10', name: 'Gaming Laptop', category: 'electronics' },
      { objectID: '11', name: 'Office Desk', category: 'furniture' }
    ]
  });
  
  await waitForIndexing(TEST_INDEX, 3);
  
  const result = await client.search({
    requests: [{ indexName: TEST_INDEX, query: 'laptop' }]
  });
  
  if (result.results[0].nbHits !== 1) {
    throw new Error(`Expected 1 hit for 'laptop', got ${result.results[0].nbHits}`);
  }
});

test('POST /1/indexes/{indexName}/query - filters', async () => {
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      attributesForFaceting: ['category']
    }
  });
  
  await client.saveObjects({
    indexName: TEST_INDEX,
    objects: [
      { objectID: '10', name: 'Gaming Laptop', category: 'electronics' }
    ]
  });
  
  await waitForIndexing(TEST_INDEX, 3);
  
  const result = await client.search({
    requests: [{
      indexName: TEST_INDEX,
      query: '',
      filters: 'category:electronics'
    }]
  });
  
  if (result.results[0].nbHits !== 1) {
    throw new Error(`Expected 1 electronics hit, got ${result.results[0].nbHits}`);
  }
});

// https://www.algolia.com/doc/api-reference/api-parameters/numericFilters
test('numeric inequalities include exact decimal boundaries', async () => {
  const indexName = `${TEST_INDEX}_float_filters`;
  try {
    const ratings = [4, 4.499, 4.5, 4.501, 5];
    for (const { taskID } of await client.saveObjects({ indexName, objects: ratings.map(rating => ({ objectID: String(rating), rating })) })) {
      await client.waitForTask({ indexName, taskID });
    }
    for (const [op, bound, predicate] of [
      ['>', 4, x => x > 4], ['<', 5, x => x < 5],
      ['>', 4.4, x => x > 4.4], ['<', 4.5, x => x < 4.5],
      ['>=', 4.5, x => x >= 4.5], ['<=', 4.5, x => x <= 4.5],
    ]) {
      for (const searchParams of [{ numericFilters: [`rating ${op} ${bound}`] }, { filters: `rating ${op} ${bound}` }]) {
        const result = await client.searchSingleIndex({ indexName, searchParams });
        const actual = result.hits.map(hit => hit.rating).sort();
        if (JSON.stringify(actual) !== JSON.stringify(ratings.filter(predicate))) throw new Error(`Incorrect ${JSON.stringify(searchParams)}: ${actual}`);
      }
    }
  } finally { await cleanupIndexes([indexName]); }
});

test('POST /1/indexes/{indexName}/query - numeric range', async () => {
  await client.saveObjects({
    indexName: TEST_INDEX,
    objects: [
      { objectID: '20', name: 'Cheap Item', price: 50 },
      { objectID: '21', name: 'Expensive Item', price: 500 }
    ]
  });
  
  await waitForIndexing(TEST_INDEX, 5);
  
  const result = await client.search({
    requests: [{
      indexName: TEST_INDEX,
      query: '',
      filters: 'price >= 200'
    }]
  });
  
  if (result.results[0].nbHits !== 1) {
    throw new Error(`Expected 1 hit for price >= 200, got ${result.results[0].nbHits}`);
  }
});

// https://www.algolia.com/doc/api-reference/api-parameters/facetFilters
test('facetFilters negate values and preserve escaped minus signs', async () => {
  const indexName = `${TEST_INDEX}_negative_facets`;
  try {
    const { taskID } = await client.setSettings({ indexName, indexSettings: { attributesForFaceting: ['brand'] } });
    await client.waitForTask({ indexName, taskID });
    for (const { taskID } of await client.saveObjects({ indexName, objects: ['Apple', 'Samsung', '-Apple'].map(brand => ({ objectID: brand, brand })) })) {
      await client.waitForTask({ indexName, taskID });
    }
    for (const [facetFilters, expected] of [
      [['brand:-Apple'], ['-Apple', 'Samsung']],
      [['brand:\\-Apple'], ['-Apple']],
      [['brand:-Apple', 'brand:Samsung'], ['Samsung']],
      [[['brand:-Apple', 'brand:Apple']], ['-Apple', 'Apple', 'Samsung']],
    ]) {
      const result = await client.searchSingleIndex({ indexName, searchParams: { facetFilters } });
      if (JSON.stringify(result.hits.map(hit => hit.objectID).sort()) !== JSON.stringify(expected)) throw new Error(`Incorrect facetFilters ${JSON.stringify(facetFilters)}`);
    }
  } finally { await cleanupIndexes([indexName]); }
});

test('POST /1/indexes/{indexName}/query - facets', async () => {
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      attributesForFaceting: ['category']
    }
  });
  
  await client.saveObjects({
    indexName: TEST_INDEX,
    objects: [
      { objectID: '10', name: 'Gaming Laptop', category: 'electronics' },
      { objectID: '11', name: 'Office Desk', category: 'furniture' }
    ]
  });
  
  await waitForIndexing(TEST_INDEX, 5);
  
  const result = await client.search({
    requests: [{
      indexName: TEST_INDEX,
      query: '',
      facets: ['category']
    }]
  });
  
  if (!result.results[0].facets?.category) {
    throw new Error('Missing facets in response');
  }
  
  const facets = result.results[0].facets.category;
  if (facets.electronics !== 1) {
    throw new Error(`Expected electronics:1, got ${facets.electronics}`);
  }
});

// https://www.algolia.com/doc/api-reference/api-parameters/offset
test('offset and length paginate single-index and multi-index searches', async () => {
  const indexName = `${TEST_INDEX}_offset`;
  try {
    for (const { taskID } of await client.saveObjects({ indexName, objects: Array.from({ length: 6 }, (_, n) => ({ objectID: String(n), name: 'item' })) })) {
      await client.waitForTask({ indexName, taskID });
    }
    const all = await client.searchSingleIndex({ indexName, searchParams: { hitsPerPage: 10 } });
    const ids = result => result.hits.map(hit => hit.objectID);
    for (const searchParams of [{ offset: 1, length: 2, page: 4 }, { params: 'offset=1&length=2' }]) {
      const single = await client.searchSingleIndex({ indexName, searchParams });
      const batch = await client.search({ requests: [{ indexName, ...searchParams }] });
      for (const result of [single, batch.results[0]]) {
        if (JSON.stringify(ids(result)) !== JSON.stringify(ids(all).slice(1, 3)) || result.offset !== 1 || result.length !== 2 || result.nbHits !== 6) throw new Error('Incorrect offset/length window or metadata');
      }
    }
  } finally { await cleanupIndexes([indexName]); }
});

test('POST /1/indexes/*/queries - multi-index search', async () => {
  const result = await client.search({
    requests: [
      { indexName: TEST_INDEX, query: 'laptop' },
      { indexName: TEST_INDEX, query: 'desk' }
    ]
  });
  
  if (result.results.length !== 2) {
    throw new Error(`Expected 2 results, got ${result.results.length}`);
  }
});

test('POST /1/indexes/*/objects - bulk retrieval', async () => {
  const result = await client.getObjects({
    requests: [
      { indexName: TEST_INDEX, objectID: '1' },
      { indexName: TEST_INDEX, objectID: '10' },
      { indexName: TEST_INDEX, objectID: 'missing' }
    ]
  });
  
  if (result.results.length !== 3) {
    throw new Error(`Expected 3 results, got ${result.results.length}`);
  }
  
  if (result.results[0].objectID !== '1') {
    throw new Error('First object incorrect');
  }
  
  if (result.results[2] !== null) {
    throw new Error('Missing object should return null');
  }
});

test('POST /1/indexes/*/objects - attributesToRetrieve', async () => {
  const result = await client.getObjects({
    requests: [
      { indexName: TEST_INDEX, objectID: '10', attributesToRetrieve: ['name'] }
    ]
  });
  
  if (result.results[0].category !== undefined) {
    throw new Error('Category should be filtered out');
  }
  
  if (!result.results[0].name) {
    throw new Error('Name should be present');
  }
});

test('POST /1/indexes/{indexName}/browse - cursor pagination', async () => {
  await client.saveObjects({
    indexName: BROWSE_TEST_INDEX,
    objects: [
      { objectID: 'b1', name: 'Browse Item 1' },
      { objectID: 'b2', name: 'Browse Item 2' },
      { objectID: 'b3', name: 'Browse Item 3' },
      { objectID: 'b4', name: 'Browse Item 4' },
      { objectID: 'b5', name: 'Browse Item 5' }
    ]
  });

  await waitForIndexing(BROWSE_TEST_INDEX, 5);

  const page1 = await client.browse({
    indexName: BROWSE_TEST_INDEX,
    browseParams: { hitsPerPage: 2 }
  });
  
  if (!page1.cursor) {
    throw new Error('Missing cursor in response');
  }
  
  if (page1.hits.length !== 2) {
    throw new Error(`Expected 2 hits, got ${page1.hits.length}`);
  }
  
  const page2 = await client.browse({
    indexName: BROWSE_TEST_INDEX,
    browseParams: { cursor: page1.cursor, hitsPerPage: 2 }
  });
  
  if (page2.hits.length < 1) {
    throw new Error('Second page should have hits');
  }

  // The stock helper stops only when the response has no `cursor` key
  // (`response.cursor === undefined`); an explicit null makes it loop.
  const exported = [];
  let pages = 0;
  await client.browseObjects({
    indexName: BROWSE_TEST_INDEX,
    browseParams: { hitsPerPage: 2 },
    aggregator: (response) => {
      pages += 1;
      if (pages > 3) {
        throw new Error(`browseObjects did not stop after ${pages} pages`);
      }
      exported.push(...response.hits.map((hit) => hit.objectID));
    },
  });
  if (exported.sort().join() !== 'b1,b2,b3,b4,b5') {
    throw new Error(`browseObjects exported ${exported.join()}`);
  }
});

test('POST /1/indexes/{indexName}/deleteByQuery', async () => {
  await client.deleteBy({
    indexName: TEST_INDEX,
    deleteByParams: {
      filters: 'category:furniture'
    }
  });
  
  await waitForIndexing(TEST_INDEX, 4);
  
  const result = await client.search({
    requests: [{
      indexName: TEST_INDEX,
      query: '',
      filters: 'category:furniture'
    }]
  });
  
  if (result.results[0].nbHits !== 0) {
    throw new Error(`Expected 0 furniture items, got ${result.results[0].nbHits}`);
  }
});

test('POST /1/indexes/{indexName}/clear', async () => {
  await client.clearObjects({ indexName: TEST_INDEX });
  
  await waitForIndexing(TEST_INDEX, 0);
  
  const result = await client.search({
    requests: [{ indexName: TEST_INDEX, query: '' }]
  });
  
  if (result.results[0].nbHits !== 0) {
    throw new Error(`Expected 0 hits after clear, got ${result.results[0].nbHits}`);
  }
});

test('GET /1/indexes - list indices', async () => {
  const result = await client.listIndices();
  
  if (!Array.isArray(result.items)) {
    throw new Error('Expected items array');
  }
  
  const found = result.items.find(idx => idx.name === TEST_INDEX);
  if (!found) {
    throw new Error(`Test index ${TEST_INDEX} not in list`);
  }
});

test('POST /1/indexes/{indexName}/settings - set settings', async () => {
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      attributesForFaceting: ['brand', 'category'],
      searchableAttributes: ['name', 'description'],
      ranking: ['typo', 'geo', 'words', 'filters', 'proximity', 'attribute', 'exact', 'custom']
    }
  });
  
  const settings = await client.getSettings({ indexName: TEST_INDEX });
  
  if (settings.attributesForFaceting.length !== 2) {
    throw new Error('attributesForFaceting not saved');
  }
});

test('GET /1/indexes/{indexName}/settings - get settings', async () => {
  const settings = await client.getSettings({ indexName: TEST_INDEX });
  
  if (!Array.isArray(settings.attributesForFaceting)) {
    throw new Error('Missing attributesForFaceting');
  }
});

test('POST /1/indexes/{indexName}/facets/{facetName}/query - facet search', async () => {
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      attributesForFaceting: ['searchable(brand)']
    }
  });
  
  await client.saveObjects({
    indexName: TEST_INDEX,
    objects: [
      { objectID: '30', brand: 'Apple' },
      { objectID: '31', brand: 'Samsung' },
      { objectID: '32', brand: 'Apparel Co' }
    ]
  });
  
  await waitForIndexing(TEST_INDEX, 3);
  
  const response = await fetch(`${FLAPJACK_URL}/1/indexes/${TEST_INDEX}/facets/brand/query`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'x-algolia-api-key': FLAPJACK_ADMIN_KEY,
      'x-algolia-application-id': 'flapjack'
    },
    body: JSON.stringify({ facetQuery: 'app' })
  });

  if (!response.ok) {
    throw new Error(`Facet search request failed (${response.status}): ${await response.text()}`);
  }

  const result = await response.json();
  const hits = result.facetHits || result.hits || [];
  if (!Array.isArray(hits)) {
    throw new Error(`Unexpected facet response shape: ${JSON.stringify(result)}`);
  }
  if (hits.length !== 2) {
    throw new Error(`Expected 2 facet hits for 'app', got ${hits.length}`);
  }
});

// =========================================================================
// Stage 1 Settings Round-Trip
// =========================================================================

test('PUT/GET settings - numericAttributesForFiltering round-trip', async () => {
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      numericAttributesForFiltering: ['price', 'rating']
    }
  });

  const settings = await client.getSettings({ indexName: TEST_INDEX });
  if (!Array.isArray(settings.numericAttributesForFiltering)) {
    throw new Error(`Expected numericAttributesForFiltering array, got ${typeof settings.numericAttributesForFiltering}`);
  }
  if (settings.numericAttributesForFiltering.length !== 2) {
    throw new Error(`Expected 2 items, got ${settings.numericAttributesForFiltering.length}`);
  }
  if (!settings.numericAttributesForFiltering.includes('price')) {
    throw new Error('Expected "price" in numericAttributesForFiltering');
  }
  if (!settings.numericAttributesForFiltering.includes('rating')) {
    throw new Error('Expected "rating" in numericAttributesForFiltering');
  }
});

test('PUT/GET settings - searchableAttributes with unordered() round-trip', async () => {
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      searchableAttributes: ['unordered(name)', 'brand', 'unordered(description)']
    }
  });

  const settings = await client.getSettings({ indexName: TEST_INDEX });
  if (!Array.isArray(settings.searchableAttributes)) {
    throw new Error(`Expected searchableAttributes array, got ${typeof settings.searchableAttributes}`);
  }
  if (!settings.searchableAttributes.includes('unordered(name)')) {
    throw new Error(`Expected 'unordered(name)' in searchableAttributes, got: ${JSON.stringify(settings.searchableAttributes)}`);
  }
  if (!settings.searchableAttributes.includes('unordered(description)')) {
    throw new Error(`Expected 'unordered(description)' in searchableAttributes, got: ${JSON.stringify(settings.searchableAttributes)}`);
  }

  // Restore
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      searchableAttributes: ['name', 'description']
    }
  });
});

test('PUT/GET settings - allowCompressionOfIntegerArray round-trip', async () => {
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      allowCompressionOfIntegerArray: true
    }
  });

  const settings = await client.getSettings({ indexName: TEST_INDEX });
  if (settings.allowCompressionOfIntegerArray !== true) {
    throw new Error(`Expected allowCompressionOfIntegerArray=true, got ${settings.allowCompressionOfIntegerArray}`);
  }

  // Set to false and verify
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      allowCompressionOfIntegerArray: false
    }
  });

  const settings2 = await client.getSettings({ indexName: TEST_INDEX });
  if (settings2.allowCompressionOfIntegerArray !== false) {
    throw new Error(`Expected allowCompressionOfIntegerArray=false, got ${settings2.allowCompressionOfIntegerArray}`);
  }
});

// =========================================================================
// API Key CRUD
// =========================================================================

test('POST /1/keys - create API key', async () => {
  const response = await fetch(`${FLAPJACK_URL}/1/keys`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'x-algolia-api-key': FLAPJACK_ADMIN_KEY,
      'x-algolia-application-id': 'flapjack'
    },
    body: JSON.stringify({
      acl: ['search', 'browse'],
      description: 'SDK matrix test key',
      indexes: [TEST_INDEX]
    })
  });

  if (!response.ok) {
    throw new Error(`Create key failed (${response.status}): ${await response.text()}`);
  }

  const result = await response.json();
  if (!result.key) {
    throw new Error('Expected "key" in create key response');
  }

  // Store for subsequent tests
  globalThis.__testApiKey = result.key;
});

test('GET /1/keys - list API keys', async () => {
  const response = await fetch(`${FLAPJACK_URL}/1/keys`, {
    headers: {
      'x-algolia-api-key': FLAPJACK_ADMIN_KEY,
      'x-algolia-application-id': 'flapjack'
    }
  });

  if (!response.ok) {
    throw new Error(`List keys failed (${response.status}): ${await response.text()}`);
  }

  const result = await response.json();
  if (!Array.isArray(result.keys)) {
    throw new Error(`Expected "keys" array, got ${typeof result.keys}`);
  }
});

test('GET /1/keys/:key - get specific API key', async () => {
  const key = globalThis.__testApiKey;
  if (!key) throw new Error('No test API key from previous test');

  const response = await fetch(`${FLAPJACK_URL}/1/keys/${key}`, {
    headers: {
      'x-algolia-api-key': FLAPJACK_ADMIN_KEY,
      'x-algolia-application-id': 'flapjack'
    }
  });

  if (!response.ok) {
    throw new Error(`Get key failed (${response.status}): ${await response.text()}`);
  }

  const result = await response.json();
  if (result.value !== key) {
    throw new Error(`Expected key value "${key}", got "${result.value}"`);
  }
});

test('DELETE /1/keys/:key - delete API key', async () => {
  const key = globalThis.__testApiKey;
  if (!key) throw new Error('No test API key from previous test');

  const response = await fetch(`${FLAPJACK_URL}/1/keys/${key}`, {
    method: 'DELETE',
    headers: {
      'x-algolia-api-key': FLAPJACK_ADMIN_KEY,
      'x-algolia-application-id': 'flapjack'
    }
  });

  if (!response.ok) {
    throw new Error(`Delete key failed (${response.status}): ${await response.text()}`);
  }

  // Verify key is gone
  const getResponse = await fetch(`${FLAPJACK_URL}/1/keys/${key}`, {
    headers: {
      'x-algolia-api-key': FLAPJACK_ADMIN_KEY,
      'x-algolia-application-id': 'flapjack'
    }
  });

  if (getResponse.ok) {
    throw new Error('Key should have been deleted but GET returned 200');
  }
});

// =========================================================================
// InstantSearch Response Shapes
// =========================================================================

// https://www.algolia.com/doc/api-reference/api-methods/save-synonym
test('camelCase oneWaySynonym accepts the classic client body and stays directed', async () => {
  const indexName = `${TEST_INDEX}_oneway`;
  try {
    for (const { taskID } of await client.saveObjects({ indexName, objects: [{ objectID: 'tablet', name: 'tablet' }, { objectID: 'ipad', name: 'ipad' }] })) {
      await client.waitForTask({ indexName, taskID });
    }
    const { taskID } = await client.saveSynonym({ indexName, objectID: 'directed', synonymHit: { objectID: 'directed', type: 'oneWaySynonym', input: 'tablet', synonyms: ['ipad'] } });
    await client.waitForTask({ indexName, taskID });
    const forward = await client.searchSingleIndex({ indexName, searchParams: { query: 'tablet', typoTolerance: false } });
    const reverse = await client.searchSingleIndex({ indexName, searchParams: { query: 'ipad', typoTolerance: false } });
    if (JSON.stringify(forward.hits.map(hit => hit.objectID).sort()) !== JSON.stringify(['ipad', 'tablet'])) throw new Error('Missing forward synonym expansion');
    if (JSON.stringify(reverse.hits.map(hit => hit.objectID)) !== JSON.stringify(['ipad'])) throw new Error('One-way synonym expanded in reverse');
  } finally { await cleanupIndexes([indexName]); }
});

test('Search response - InstantSearch-compatible shape (hits, facets, pagination, highlighting)', async () => {
  // Ensure we have data and faceting configured
  await setSettingsAndWait({
    indexName: TEST_INDEX,
    indexSettings: {
      attributesForFaceting: ['brand', 'category'],
      searchableAttributes: ['name']
    }
  });

  await client.saveObjects({
    indexName: TEST_INDEX,
    objects: [
      { objectID: 'is_1', name: 'InstantSearch Test Product', brand: 'TestBrand', category: 'TestCat' }
    ]
  });

  await waitForIndexing(TEST_INDEX, 4);

  const result = await client.search({
    requests: [{
      indexName: TEST_INDEX,
      query: 'InstantSearch',
      facets: ['brand', 'category'],
      hitsPerPage: 5,
      page: 0
    }]
  });

  const r = result.results[0];

  // hits array
  if (!Array.isArray(r.hits)) {
    throw new Error('Missing hits array');
  }

  // pagination metadata
  if (typeof r.nbHits !== 'number') throw new Error(`nbHits must be number, got ${typeof r.nbHits}`);
  if (typeof r.page !== 'number') throw new Error(`page must be number, got ${typeof r.page}`);
  if (typeof r.nbPages !== 'number') throw new Error(`nbPages must be number, got ${typeof r.nbPages}`);
  if (typeof r.hitsPerPage !== 'number') throw new Error(`hitsPerPage must be number, got ${typeof r.hitsPerPage}`);
  if (typeof r.processingTimeMS !== 'number') throw new Error(`processingTimeMS must be number, got ${typeof r.processingTimeMS}`);

  // facets object
  if (!r.facets || typeof r.facets !== 'object') {
    throw new Error('Missing facets object in response');
  }

  // _highlightResult in hits
  if (r.hits.length > 0) {
    const hit = r.hits[0];
    if (!hit._highlightResult) {
      throw new Error('Missing _highlightResult in hit');
    }
    if (!hit.objectID) {
      throw new Error('Missing objectID in hit');
    }
  }
});

test('DELETE /1/indexes/{indexName} - delete index', async () => {
  const tempIndex = 'temp_' + Date.now();
  
  const createResponse = await fetch(`${FLAPJACK_URL}/1/indexes/${tempIndex}/batch`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'x-algolia-api-key': FLAPJACK_ADMIN_KEY,
      'x-algolia-application-id': 'flapjack'
    },
    body: JSON.stringify({
      requests: [{ action: 'addObject', body: { objectID: '1', name: 'Test' } }]
    })
  });
  if (!createResponse.ok) {
    throw new Error(`Create index failed (${createResponse.status}): ${await createResponse.text()}`);
  }
  
  await waitForIndexing(tempIndex, 1);
  
  const deleteResponse = await fetch(`${FLAPJACK_URL}/1/indexes/${tempIndex}`, {
    method: 'DELETE',
    headers: {
      'x-algolia-api-key': FLAPJACK_ADMIN_KEY,
      'x-algolia-application-id': 'flapjack'
    }
  });
  if (!deleteResponse.ok) {
    throw new Error(`Delete index failed (${deleteResponse.status}): ${await deleteResponse.text()}`);
  }
  
  if (!(await waitForIndexMissing(tempIndex))) {
    throw new Error('Timed out waiting for index to disappear from /1/indexes');
  }
});

runAllTests({
  banner: 'Contract Tests',
  setup: cleanup,
  cleanup,
});
