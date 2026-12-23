#!/usr/bin/env node
/**
 * Runs before `npm publish`: a package without the binary of a platform
 * would install there and then not work. See .github/workflows/native.yml.
 */
const fs = require('node:fs');
const path = require('node:path');

const platforms = [
  'darwin-arm64',
  'darwin-x64',
  'linux-arm64-gnu',
  'linux-arm64-musl',
  'linux-x64-gnu',
  'linux-x64-musl',
  'win32-arm64',
  'win32-x64',
];

const missing = platforms
  .map((platform) => `native/compress-pdf-native.${platform}.node`)
  .filter((file) => !fs.existsSync(path.resolve(__dirname, '..', file)));
if (missing.length > 0) {
  console.error(`Cannot publish, missing:\n  ${missing.join('\n  ')}`);
  process.exit(1);
}
