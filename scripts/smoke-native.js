#!/usr/bin/env node
/**
 * Check that the native engine built for this machine loads and works.
 * Needs no dependencies, so it runs in a bare Node image.
 */
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const root = path.resolve(__dirname, '..');
const prefix = `compress-pdf-native.${process.platform}-${process.arch}`;
const names = fs
  .readdirSync(path.join(root, 'native'))
  .filter((name) => name.startsWith(prefix) && name.endsWith('.node'));
assert.strictEqual(names.length, 1, `expected one ${prefix}*.node`);

async function main() {
  const native = require(path.join(root, 'native', names[0]));
  const example = path.join(root, 'examples', 'A17_FlightPlan-protected.pdf');
  const input = fs.readFileSync(example);
  const { data } = await native.compress([input], {
    password: 'a17',
    pages: [2, 1],
  });
  const { pages, images } = await native.analyze(data);
  assert.deepStrictEqual({ pages, images }, { pages: 2, images: 2 });
  console.log(`${names[0]}: ok`);
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
