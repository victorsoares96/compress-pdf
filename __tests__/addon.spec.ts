import fs from 'fs';
import path from 'path';
import { describe, expect, it } from 'vitest';
import analyze from '../src/analyze';
import compress from '../src/compress';
import split from '../src/split';
import { loadNativeBinding, nativeBindingName } from '../src/native';
import { parsePDF, tempDir } from './test.helper';

const root = path.resolve(__dirname, '..');
const addon = path.join(root, 'native', nativeBindingName());
const scan = path.join(root, 'examples', 'A17_FlightPlan.pdf');
const locked = path.join(root, 'examples', 'A17_FlightPlan-protected.pdf');
const pdfPassword = 'a17';

// Build it with `npm run native:build`. CI always does.
describe.skipIf(!fs.existsSync(addon))('with the real addon', () => {
  it('makes a scan much smaller and keeps its text', async () => {
    const original = await parsePDF({ data: fs.readFileSync(scan) });
    const result = await compress(scan);
    expect(result.compressionRatio).toBeLessThan(0.42);
    const parsed = await parsePDF({ data: result });
    expect(parsed.numpages).toBe(original.numpages);
    expect(parsed.text).toBe(original.text);
  }, 60000);

  it('opens a protected PDF and protects the result', async () => {
    const result = await compress(locked, { pdfPassword, pages: '5,1-2' });
    await expect(parsePDF({ data: result })).rejects.toThrow();
    const read = await parsePDF({ data: result, password: pdfPassword });
    expect(read.numpages).toBe(3);
  });

  it('removes the password', async () => {
    const result = await compress(locked, {
      pdfPassword,
      pages: '1',
      removePasswordAfterCompression: true,
    });
    expect((await parsePDF({ data: result })).numpages).toBe(1);
  });

  it.each([undefined, 'wrong'])('refuses the password %s', async (password) => {
    await expect(compress(locked, { pdfPassword: password })).rejects.toThrow(
      /pdfPassword is missing or wrong/
    );
  });

  it('repairs a file whose index is gone', async () => {
    const part = await compress(scan, { pages: '1-3' });
    const cut = part.subarray(0, part.lastIndexOf('startxref'));
    const result = await compress(cut);
    expect((await parsePDF({ data: result })).numpages).toBe(3);
    await expect(compress(part.subarray(0, 5000))).rejects.toThrow(
      /Failed to process the PDF/
    );
  });

  it('joins, analyzes and splits', async () => {
    const part = await compress(scan, { pages: '1-3' });
    const joined = await compress([part, part]);
    expect(await analyze(joined)).toMatchObject({ pages: 6, kind: 'scanned' });
    const { files } = await split(joined, {
      output: path.join(tempDir(), '%d.pdf'),
    });
    expect(files).toHaveLength(6);
    expect(await analyze(files[5])).toMatchObject({ pages: 1, images: 1 });
  });

  it('leaves the thread pool of Node free while it works', async () => {
    const bytes = fs.readFileSync(scan);
    const binding = loadNativeBinding();
    // As many jobs as the pool has threads. If they ran there, the file
    // lookup could only finish after one of them.
    // A few pages are enough: each job still parses the whole file.
    const pages = Array.from({ length: 20 }, (_, index) => index + 1);
    const jobs = Array.from({ length: 4 }, () =>
      binding
        .compress([bytes], { dpi: 100, quality: 60, pages })
        .then(() => 'job')
    );
    const lookup = fs.promises.stat(scan).then(() => 'lookup');
    expect(await Promise.race([...jobs, lookup])).toBe('lookup');
    await Promise.all(jobs);
  }, 60000);
});
