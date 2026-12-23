import fs from 'fs';
import os from 'os';
import path from 'path';
import { Readable } from 'stream';
import { buffer } from 'stream/consumers';
import { afterEach, describe, expect, it, vi } from 'vitest';
import analyze from '../src/analyze';
import compress, { compressStream } from '../src/compress';
import { CompressPdfError, type Options } from '../src/types';
import {
  nativeBindingName,
  nativeSemaphore,
  resetNativeSemaphoreForTests,
  setNativeBindingForTests,
} from '../src/native';
import { fakeBinding, finished, INPUT, OUTPUT, tempDir } from './test.helper';

function useBinding(...args: Parameters<typeof fakeBinding>) {
  const binding = fakeBinding(...args);
  setNativeBindingForTests(binding);
  return binding;
}

function inputFile(bytes: Buffer = INPUT): string {
  const file = path.join(tempDir(), 'in.pdf');
  fs.writeFileSync(file, bytes);
  return file;
}

afterEach(() => {
  setNativeBindingForTests(undefined);
  resetNativeSemaphoreForTests();
  vi.unstubAllEnvs();
});

/** Settings of every call to the addon for these options. */
async function settingsFor(options: Options): Promise<unknown[]> {
  const binding = useBinding();
  await compress(INPUT, options);
  return binding.compress.mock.calls.map((call) => call[1]);
}

describe('options', () => {
  it.each<[Options, object]>([
    [{}, { dpi: 100, quality: 60 }],
    // The CLI passes undefined for a flag that is not there.
    [
      { resolution: undefined, imageQuality: undefined, pages: undefined },
      { dpi: 100, quality: 60 },
    ],
    [
      { resolution: 'screen', imageQuality: 72 },
      { dpi: 72, quality: 50 },
    ],
    // Fonts and no images: vector, so `printer`.
    [{ resolution: 'auto' }, { dpi: 100, quality: 80 }],
  ])('turns %o into %o and nothing else', async (options, expected) => {
    expect(await settingsFor(options)).toEqual([expected]);
  });

  it.each<[Options, object]>([
    [{ resolution: 'printer' }, { quality: 80 }],
    [{ resolution: 'prepress' }, { quality: 90 }],
    [{ resolution: 'default' }, { quality: 90, keepResolution: true }],
    [{ pdfPassword: 'pw' }, { password: 'pw', keepPassword: true }],
    [
      { pdfPassword: 'pw', removePasswordAfterCompression: true },
      { password: 'pw', keepPassword: false },
    ],
    [{ pages: '3-1, 5' }, { pages: [3, 2, 1, 5] }],
    [{ compatibilityLevel: 1.7 }, { compatibilityLevel: 1.7 }],
    [{ stripMetadata: true }, { stripMetadata: true }],
    [
      { sanitize: true, setMetadata: { title: 'ção' } },
      { sanitize: true, title: 'ção' },
    ],
  ])('passes %o on', async (options, expected) => {
    expect((await settingsFor(options))[0]).toMatchObject(expected);
  });

  it.each<[object, RegExp]>([
    [{ resolution: 'tiny' }, /Invalid resolution "tiny"/],
    [{ imageQuality: NaN }, /imageQuality must be between 1 and 600/],
    [{ imageQuality: 601 }, /imageQuality must be between 1 and 600/],
    [{ compatibilityLevel: NaN }, /compatibilityLevel must be between 1.4/],
    [{ compatibilityLevel: 1.3 }, /compatibilityLevel must be between 1.4/],
    [{ targetSize: 0 }, /targetSize must be a positive number/],
    [{ targetSize: Infinity }, /targetSize must be a positive number/],
    [{ setMetadata: { title: 1 } }, /setMetadata.title must be a string/],
    [{ pages: '' }, /pages must be a list/],
    [{ pages: '1-' }, /pages must be a list/],
    [{ pages: '0' }, /page/],
    [{ pdfa: '2b' }, /pdfa is no longer supported/],
  ])('rejects %o before any work', async (options, message) => {
    const binding = useBinding();
    const error = await compress(INPUT, options as Options).catch((e) => e);
    expect(error).toBeInstanceOf(CompressPdfError);
    expect(error.message).toMatch(message);
    expect(binding.compress).not.toHaveBeenCalled();
  });

  it.each<Options>([
    { pages: '1' },
    { resolution: 'auto' },
    { returnOriginalIfLarger: true },
  ])('rejects %o with more than one PDF', async (options) => {
    useBinding();
    await expect(compress([INPUT, INPUT], options)).rejects.toThrow(
      /more than one PDF|single PDF/
    );
  });

  it('explains a page past the end', async () => {
    const binding = useBinding(async () => {
      throw new Error('COMPRESS_PDF_PAGES: 4');
    });
    await expect(compress(INPUT, { pages: '1-500000000' })).rejects.toThrow(
      'pages goes past the end of the PDF (4 pages)'
    );
    // The huge range was never built.
    expect(binding.compress.mock.calls[0][1]?.pages).toHaveLength(1);
  });
});

describe('targetSize', () => {
  const sized = (sizes: (number | Error)[]) =>
    useBinding(async () => {
      const next = sizes.shift() ?? 99;
      if (next instanceof Error) throw next;
      return finished(Buffer.alloc(next));
    });

  it('steps down and stops at the first fit', async () => {
    const binding = sized([90, 50, 20, 10]);
    const result = await compress(INPUT, { targetSize: 20, pages: '2' });
    expect(result.compressedSize).toBe(20);
    expect(binding.compress).toHaveBeenCalledTimes(3);
    expect(binding.compress.mock.calls[2][1]).toEqual({
      dpi: 72,
      quality: 50,
      keepResolution: false,
      pages: [2],
    });
  });

  it('writes the smallest result when none fits', async () => {
    const binding = sized([90, 40, 60, 70, 80, 85]);
    const output = path.join(tempDir(), 'out.pdf');
    const result = await compress(INPUT, { targetSize: 5, output });
    expect(result.compressedSize).toBe(40);
    expect(fs.statSync(output).size).toBe(40);
    expect(binding.compress).toHaveBeenCalledTimes(6);
  });

  it('keeps the best result when a later step fails', async () => {
    sized([90, new Error('COMPRESS_PDF_NATIVE: no')]);
    const result = await compress(INPUT, { targetSize: 5 });
    expect(result.compressedSize).toBe(90);
  });
});

describe('inputs', () => {
  it.each<[string, () => Parameters<typeof compress>[0]]>([
    ['a path', () => inputFile()],
    ['a Buffer', () => INPUT],
    // Only the bytes of the view, not of the memory behind it.
    [
      'a view',
      () =>
        new Uint8Array(Buffer.concat([INPUT, INPUT])).subarray(0, INPUT.length),
    ],
    ['an ArrayBuffer', () => new Uint8Array(INPUT).buffer],
    ['a stream', () => Readable.from([INPUT])],
    ['a web stream', () => new Blob([new Uint8Array(INPUT)]).stream() as never],
  ])('reads %s without a temp file', async (_name, source) => {
    const binding = useBinding();
    const file = source();
    const writeFile = vi.spyOn(fs.promises, 'writeFile');
    try {
      const result = await compress(file);
      expect(result.originalSize).toBe(INPUT.length);
      expect(writeFile).not.toHaveBeenCalled();
    } finally {
      writeFile.mockRestore();
    }
    expect(binding.compress.mock.calls[0][0]).toEqual([INPUT]);
  });

  it('joins several in order', async () => {
    const binding = useBinding();
    const second = Buffer.from('%PDF second\n');
    const result = await compress([inputFile(), Readable.from([second])]);
    expect(binding.compress.mock.calls[0][0]).toEqual([INPUT, second]);
    expect(result.originalSize).toBe(INPUT.length + second.length);
  });

  it.each<[string, () => unknown, RegExp]>([
    ['an empty list', () => [], /at least one PDF/],
    ['no source', () => undefined, /at least one PDF/],
    ['an empty view', () => new Uint8Array(0), /the PDF is empty/],
    ['an empty Buffer', () => Buffer.alloc(0), /the PDF is empty/],
    ['an empty stream', () => Readable.from([]), /the PDF is empty/],
    ['a missing file', () => 'nope.pdf', /File not found: nope.pdf/],
  ])('rejects %s', async (_name, source, message) => {
    const binding = useBinding();
    await expect(compress(source() as never)).rejects.toThrow(message);
    expect(binding.compress).not.toHaveBeenCalled();
  });
});

describe('results', () => {
  it('returns a Buffer with the sizes on it', async () => {
    useBinding();
    const result = await compress(INPUT);
    expect(Buffer.from(result)).toEqual(OUTPUT);
    expect(result.buffer).toBeInstanceOf(ArrayBuffer);
    expect(result).toMatchObject({
      originalSize: INPUT.length,
      compressedSize: OUTPUT.length,
      compressionRatio: OUTPUT.length / INPUT.length,
    });
    expect(Object.keys(result)).not.toContain('originalSize');
  });

  it('writes to output instead', async () => {
    useBinding();
    const output = path.join(tempDir(), 'out.pdf');
    const result = await compress(INPUT, { output });
    expect(result).toEqual({
      originalSize: INPUT.length,
      compressedSize: OUTPUT.length,
      compressionRatio: OUTPUT.length / INPUT.length,
      duration: expect.any(Number),
      output,
    });
    expect(fs.readFileSync(output)).toEqual(OUTPUT);
  });

  const tiny = Buffer.from('%PDF\n');

  it('returns a larger output unless told otherwise', async () => {
    useBinding();
    expect((await compress(tiny)).compressedSize).toBe(OUTPUT.length);
  });

  it('returnOriginalIfLarger: returns a copy of the original', async () => {
    useBinding();
    const result = await compress(tiny, { returnOriginalIfLarger: true });
    expect(result).not.toBe(tiny);
    expect(Buffer.from(result)).toEqual(tiny);
    expect(tiny).not.toHaveProperty('originalSize');

    const output = path.join(tempDir(), 'out.pdf');
    await compress(tiny, { returnOriginalIfLarger: true, output });
    expect(fs.readFileSync(output)).toEqual(tiny);
  });

  it('returnOriginalIfLarger: still returns a smaller output', async () => {
    useBinding();
    const result = await compress(INPUT, { returnOriginalIfLarger: true });
    expect(Buffer.from(result)).toEqual(OUTPUT);
  });

  it('compressStream: streams the bytes and carries the sizes', async () => {
    useBinding();
    const stream = await compressStream(INPUT);
    expect(stream.originalSize).toBe(INPUT.length);
    expect(stream.compressedSize).toBe(OUTPUT.length);
    expect(await buffer(stream)).toEqual(OUTPUT);
    await expect(compressStream(INPUT, { output: 'x.pdf' })).rejects.toThrow(
      /output cannot be used/
    );
  });

  it('analyze: adds a kind and a rough gain', async () => {
    const binding = useBinding();
    expect(await analyze(INPUT, { pdfPassword: 'pw' })).toEqual({
      pages: 10,
      images: 0,
      maxImageDpi: null,
      fonts: 2,
      kind: 'vector',
      estimatedGain: 0.1,
    });
    expect(binding.analyze).toHaveBeenCalledWith(INPUT, 'pw');

    const kinds: [number, number, string][] = [
      [20, 2, 'scanned'],
      [3, 0, 'scanned'],
      [3, 2, 'mixed'],
      [0, 0, 'mixed'],
    ];
    for (const [images, fonts, kind] of kinds) {
      const found = { pages: 1, images, fonts, maxImageDpi: 300 };
      binding.analyze.mockResolvedValueOnce(found);
      expect(await analyze(INPUT)).toMatchObject({ kind, maxImageDpi: 300 });
    }
  });
});

describe('errors', () => {
  it.each([
    ['COMPRESS_PDF_ENCRYPTED: x', /protected, and pdfPassword is missing/],
    ['COMPRESS_PDF_NATIVE: damaged: x', /^Failed to process the PDF: damaged/],
  ])('explains %s', async (message, expected) => {
    useBinding(async () => {
      throw new Error(message);
    });
    const error = await compress(INPUT, { pdfPassword: 'sesame' }).catch(
      (e) => e
    );
    expect(error).toBeInstanceOf(CompressPdfError);
    expect(error.message).toMatch(expected);
    expect(`${error.message} ${error.stack} ${error.cause}`).not.toContain(
      'sesame'
    );
  });

  it('says so when there is no binary, or it does not load', async () => {
    vi.stubEnv('COMPRESS_PDF_NATIVE_PATH', path.join(tempDir(), 'no.node'));
    await expect(compress(INPUT)).rejects.toThrow(
      /no binary for this platform/
    );
    vi.stubEnv('COMPRESS_PDF_NATIVE_PATH', inputFile());
    await expect(compress(INPUT)).rejects.toThrow(/Could not load/);
  });
});

describe('limits and cancellation', () => {
  const never = (): Promise<never> => new Promise(() => {});

  it('applies the default timeout when none is given', async () => {
    useBinding(never);
    vi.useFakeTimers();
    try {
      const run = expect(compress(INPUT)).rejects.toThrow(
        /timed out after 120000 ms/
      );
      await vi.advanceTimersByTimeAsync(120_000);
      await run;
    } finally {
      vi.useRealTimers();
    }
  });

  it('times out while waiting for memory, before reading the file', async () => {
    const pdf = inputFile();
    const binding = useBinding();
    const pool = nativeSemaphore();
    const release = await pool.acquire(pool.capacity);
    const readFile = vi.spyOn(fs.promises, 'readFile');
    try {
      await expect(compress(pdf, { timeout: 30 })).rejects.toThrow(
        /timed out after 30 ms/
      );
      expect(readFile).not.toHaveBeenCalled();
      expect(pool.pending).toBe(0);
    } finally {
      readFile.mockRestore();
      release();
    }
    expect(binding.compress).not.toHaveBeenCalled();
  });

  it.each(['before', 'while waiting', 'while running'])(
    'reports an abort %s as a CompressPdfError',
    async (moment) => {
      const pdf = inputFile();
      const binding = useBinding(never);
      const pool = nativeSemaphore();
      const release =
        moment === 'while waiting'
          ? await pool.acquire(pool.capacity)
          : undefined;
      const controller = new AbortController();
      if (moment === 'before') controller.abort();

      const run = compress(pdf, {
        signal: controller.signal,
      }).catch((error: unknown) => error);
      if (moment === 'while waiting') {
        await vi.waitFor(() => expect(pool.pending).toBe(1));
      }
      if (moment === 'while running') {
        await vi.waitFor(() => expect(binding.compress).toHaveBeenCalled());
      }
      controller.abort();

      const error = await run;
      expect(error).toBeInstanceOf(CompressPdfError);
      expect((error as Error).message).toMatch(/aborted/);
      release?.();
    }
  );

  it('gives the memory back when the addon throws synchronously', async () => {
    const pdf = inputFile();
    setNativeBindingForTests(
      fakeBinding(() => {
        throw new Error('Value is not an AbortSignal');
      })
    );

    await expect(compress(pdf)).rejects.toBeInstanceOf(CompressPdfError);
    expect(nativeSemaphore().inUse).toBe(0);
  });

  it('never hands the signal of the caller to the addon', async () => {
    const pdf = inputFile();
    const binding = useBinding();
    const { signal } = new AbortController();
    const onabort = vi.fn();
    signal.onabort = onabort;

    await compress(pdf, { signal });

    expect(binding.compress.mock.calls[0]).toHaveLength(2);
    expect(signal.onabort).toBe(onabort);
  });

  it('detects the libc only once', () => {
    const platform = vi.spyOn(os, 'platform').mockReturnValue('linux');
    const getReport = vi.spyOn(process.report, 'getReport');
    try {
      nativeBindingName();
      nativeBindingName();
      expect(getReport.mock.calls.length).toBeLessThanOrEqual(1);
    } finally {
      platform.mockRestore();
      getReport.mockRestore();
    }
  });
});
