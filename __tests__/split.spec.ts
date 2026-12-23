import fs from 'fs';
import os from 'os';
import path from 'path';
import { Readable } from 'stream';
import { afterEach, describe, expect, it, vi } from 'vitest';
import split from '../src/split';
import {
  resetNativeSemaphoreForTests,
  setNativeBindingForTests,
} from '../src/native';
import { fakeBinding, finished, INPUT, OUTPUT, tempDir } from './test.helper';

/** An addon that counts how many pages it works on at once. */
function slowBinding(fail?: number) {
  let running = 0;
  const seen = { most: 0 };
  const binding = fakeBinding(async (_inputs, options) => {
    running += 1;
    seen.most = Math.max(seen.most, running);
    await new Promise((resolve) => {
      setTimeout(resolve, 10);
    });
    running -= 1;
    if (options?.pages?.[0] === fail) {
      throw new Error('COMPRESS_PDF_NATIVE: broken page');
    }
    return finished(Buffer.from(OUTPUT));
  });
  setNativeBindingForTests(binding);
  return { binding, seen };
}

afterEach(() => {
  setNativeBindingForTests(undefined);
  resetNativeSemaphoreForTests();
  vi.unstubAllEnvs();
});

describe('split', () => {
  it('writes one file per page, in the requested order', async () => {
    const { binding } = slowBinding();
    const output = path.join(tempDir(), 'new', 'page-%d.pdf');
    // A stream can be read only once, whatever the number of pages.
    const { files } = await split(Readable.from([INPUT]), {
      output,
      pages: '3-1,9',
      resolution: 'screen',
    });
    expect(files).toEqual(
      [3, 2, 1, 9].map((page) => output.replace('%d', String(page)))
    );
    files.forEach((file) => expect(fs.readFileSync(file)).toEqual(OUTPUT));
    expect(binding.compress.mock.calls).toContainEqual([
      [INPUT],
      { dpi: 100, quality: 50, pages: [3] },
    ]);
  });

  it('writes every page by default', async () => {
    slowBinding();
    const { files } = await split(INPUT, {
      output: path.join(tempDir(), '%d.pdf'),
    });
    expect(files).toHaveLength(10);
  });

  it.each([1, 3])('runs at most %i pages at once', async (concurrency) => {
    // The memory pool also limits jobs, by the number of cores.
    vi.spyOn(os, 'availableParallelism').mockReturnValue(8);
    const { seen } = slowBinding();
    await split(INPUT, {
      output: path.join(tempDir(), '%d.pdf'),
      concurrency,
    });
    expect(seen.most).toBe(concurrency);
    vi.restoreAllMocks();
  });

  it('stops and removes the files when a page fails', async () => {
    const { binding } = slowBinding(3);
    const dir = tempDir();
    await expect(
      split(INPUT, { output: path.join(dir, '%d.pdf'), concurrency: 1 })
    ).rejects.toThrow(/broken page/);
    expect(fs.readdirSync(dir)).toEqual([]);
    expect(binding.compress).toHaveBeenCalledTimes(3);
  });

  it('stops and removes the files on abort', async () => {
    const { binding } = slowBinding();
    const dir = tempDir();
    const controller = new AbortController();
    const run = split(INPUT, {
      output: path.join(dir, '%d.pdf'),
      concurrency: 1,
      signal: controller.signal,
    }).catch((error: unknown) => error);
    await vi.waitFor(() =>
      expect(binding.compress.mock.calls.length).toBeGreaterThan(1)
    );
    controller.abort();
    expect(String(await run)).toMatch(/aborted/);
    expect(fs.readdirSync(dir)).toEqual([]);
  });

  it.each<[object, RegExp]>([
    [{ output: 'page.pdf' }, /must contain %d once/],
    [{ output: '%d-%d.pdf' }, /must contain %d once/],
    [{ returnOriginalIfLarger: true }, /returnOriginalIfLarger cannot/],
    [{ concurrency: 0 }, /concurrency must be an integer from 1 to 8/],
    [{ concurrency: 9 }, /concurrency must be an integer from 1 to 8/],
    [{ pages: '1,1' }, /same page twice/],
    [{ pages: '11' }, /past the end of the PDF \(10 pages\)/],
    [{ pages: '1-500000000' }, /past the end of the PDF/],
    [{ signal: AbortSignal.abort() }, /aborted/],
  ])('rejects %o before writing', async (options, message) => {
    const { binding } = slowBinding();
    const output = path.join(tempDir(), '%d.pdf');
    await expect(split(INPUT, { output, ...options })).rejects.toThrow(message);
    expect(binding.compress).not.toHaveBeenCalled();
  });

  it('rejects a missing file', async () => {
    slowBinding();
    await expect(split('nope.pdf', { output: '%d.pdf' })).rejects.toThrow(
      /File not found: nope.pdf/
    );
  });
});
