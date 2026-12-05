import fs from 'node:fs';

export const fixtures = JSON.parse(fs.readFileSync(new URL('./product_fixtures.json', import.meta.url)));
export function profile(name) {
  if (!Object.hasOwn(fixtures.profiles, name)) throw new Error('Unknown fixture profile');
  return fixtures.profiles[name];
}

function text(seed, length) {
  let state = (seed + 1) >>> 0;
  const words = [];
  for (let i = 0; i < Math.ceil(length / 9); i++) {
    state ^= state << 13; state ^= state >>> 17; state ^= state << 5;
    words.push('word' + ((state >>> 0) % 4096).toString(16).padStart(4, '0'));
  }
  return (words.join(' ') + ' ').slice(0, length);
}

export function document(i, name, vectors = false) {
  const size = profile(name).recordBytes;
  if (size > fixtures.recordLimitBytes) throw new Error('Fixture exceeds the default record limit');
  const record = { objectID: `large-${String(i).padStart(9, '0')}`, marker: i,
    title: '', description: '', details: '', brand: `brand-${i % 128}`, department: `department-${i % 32}` };
  if (vectors) record._vectors = { default: [1, (i % 17) / 17, (i % 23) / 23] };
  const available = size - Buffer.byteLength(JSON.stringify(record));
  const third = Math.floor(available / 3);
  record.title = text(i * 3, third);
  record.description = text(i * 3 + 1, third);
  record.details = text(i * 3 + 2, available - third * 2);
  return record;
}
