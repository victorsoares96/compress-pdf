#!/usr/bin/env node
/**
 * Build the native engine (native/, napi-rs) for this machine and copy it to
 * native/compress-pdf-native.<platform>-<arch>[-gnu|-musl].node, the name
 * src/native.ts loads.
 *
 * Local/prototype only: publishing one package per platform is a job for
 * `@napi-rs/cli` in CI.
 */
const { execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const nativeDir = path.resolve(__dirname, '..', 'native');
const debug = process.argv.includes('--debug');

function libcSuffix() {
  if (os.platform() !== 'linux') return '';
  const report = process.report.getReport();
  return report.header.glibcVersionRuntime ? '-gnu' : '-musl';
}

const cargo = process.env.CARGO ?? 'cargo';
execFileSync(cargo, ['build', ...(debug ? [] : ['--release'])], {
  cwd: nativeDir,
  stdio: 'inherit',
});

const libName = {
  linux: 'libcompress_pdf_native.so',
  darwin: 'libcompress_pdf_native.dylib',
  win32: 'compress_pdf_native.dll',
}[process.platform];
if (!libName) {
  throw new Error(`unsupported platform ${process.platform}`);
}

const built = path.join(nativeDir, 'target', debug ? 'debug' : 'release', libName);
const target = path.join(
  nativeDir,
  `compress-pdf-native.${process.platform}-${process.arch}${libcSuffix()}.node`
);
fs.copyFileSync(built, target);
console.log(`native engine: ${path.relative(process.cwd(), target)}`);
