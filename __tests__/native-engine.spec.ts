import fs from 'fs';
import os from 'os';
import path from 'path';
import { Readable } from 'stream';
import { afterEach, describe, expect, it, vi } from 'vitest';
import analyze from '../src/analyze';
import compress from '../src/compress';
import split from '../src/split';
import { CompressPdfError, type Options } from '../src/types';
import {
  loadNativeBinding,
  type NativeBinding,
  nativeBindingName,
  nativeBlocker,
  nativeSemaphore,
  resetNativeSemaphoreForTests,
  setNativeBindingForTests,
} from '../src/native';
import { parsePDF } from './test.helper';

const NATIVE_OUT = Buffer.from('%PDF-1.7 native output\n');
const GS_OUT = '%PDF-1.4 ghostscript output\n';

function writeFakeGs(dir: string, payload: string): string {
  const bin = path.join(dir, 'fake-gs.js');
  fs.writeFileSync(
    bin,
    `#!/usr/bin/env node
const fs = require('fs');
const outArg = process.argv.slice(2).find((arg) => arg.startsWith('-sOutputFile='));
if (outArg) {
  fs.writeFileSync(outArg.slice('-sOutputFile='.length), ${JSON.stringify(payload)});
}
`
  );
  fs.chmodSync(bin, 0o755);
  return bin;
}

const FOUND = { pages: 10, images: 0, fonts: 2, maxImageDpi: null };

function fakeBinding(impl?: NativeBinding['compress']) {
  return {
    analyze: vi.fn<NativeBinding['analyze']>(async () => FOUND),
    compress: vi.fn<NativeBinding['compress']>(
      impl ??
        (async () => ({
          // A new Buffer each time: compress() adds properties to it.
          data: Buffer.from(NATIVE_OUT),
          stats: {
            byteDeduped: 0,
            pixelDeduped: 0,
            imagesTotal: 0,
            recompressed: 0,
          },
        }))
    ),
  };
}

function setup(): { dir: string; pdf: string; gs: string; input: Buffer } {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'compress-pdf-native-'));
  const pdf = path.join(dir, 'in.pdf');
  const input = Buffer.from(
    '%PDF-1.4\nan input bigger than the native output on purpose\n'
  );
  fs.writeFileSync(pdf, input);
  return { dir, pdf, input, gs: writeFakeGs(dir, GS_OUT) };
}

afterEach(() => {
  setNativeBindingForTests(undefined);
  resetNativeSemaphoreForTests();
});

describe('nativeBlocker', () => {
  it('accepts everything but PDF/A and very old versions', () => {
    expect(nativeBlocker({})).toBeUndefined();
    expect(
      nativeBlocker({
        pdfPassword: 'x',
        pages: '1-2',
        targetSize: 1000,
        stripMetadata: true,
        sanitize: true,
        setMetadata: { title: 't' },
        compatibilityLevel: 1.4,
        resolution: 'auto',
      })
    ).toBeUndefined();
    expect(nativeBlocker({ pdfa: '2b' })).toBe('pdfa');
    expect(nativeBlocker({ compatibilityLevel: 1.3 })).toBe(
      'compatibilityLevel under 1.4'
    );
  });
});

/** Settings of every call to the addon for these options. */
async function settingsFor(
  options: Options,
  sizes: number[] = [1]
): Promise<unknown[]> {
  const { pdf } = setup();
  const left = [...sizes];
  const binding = fakeBinding(async () => ({
    data: Buffer.alloc(left.shift() ?? 1),
    stats: { byteDeduped: 0, pixelDeduped: 0, imagesTotal: 0, recompressed: 0 },
  }));
  setNativeBindingForTests(binding);
  await compress(pdf, { engine: 'native', ...options });
  return binding.compress.mock.calls.map((call) => call[1]);
}

describe('options of the native engine', () => {
  it.each<[Options, object]>([
    [{}, { dpi: 100, quality: 60 }],
    [{ resolution: 'printer' }, { quality: 80 }],
    [{ resolution: 'prepress' }, { quality: 90, embeddedFontsOnly: true }],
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
    const [settings] = await settingsFor(options);
    expect(settings).toMatchObject(expected);
  });

  it('resolution auto: picks the preset from the content', async () => {
    // Fonts and no images: vector, so `printer`.
    const [settings] = await settingsFor({ resolution: 'auto' });
    expect(settings).toEqual({ dpi: 100, quality: 80 });
  });

  it('targetSize: steps down and stops at the first fit', async () => {
    const settings = await settingsFor({ targetSize: 20 }, [90, 50, 20, 10]);
    expect(settings).toHaveLength(3);
    expect(settings[2]).toMatchObject({ dpi: 72, quality: 50 });
  });

  it('targetSize: returns the smallest result when none fits', async () => {
    const { pdf } = setup();
    const sizes = [90, 40, 60, 70, 80, 85];
    setNativeBindingForTests(
      fakeBinding(async () => ({
        data: Buffer.alloc(sizes.shift() ?? 99),
        stats: {
          byteDeduped: 0,
          pixelDeduped: 0,
          imagesTotal: 0,
          recompressed: 0,
        },
      }))
    );
    const result = await compress(pdf, { engine: 'native', targetSize: 5 });
    expect(result.compressedSize).toBe(40);
    expect(sizes).toHaveLength(0);
  });

  it('explains a page past the end like Ghostscript does', async () => {
    const { pdf } = setup();
    const binding = fakeBinding(async () => {
      throw new Error('COMPRESS_PDF_PAGES: 4');
    });
    setNativeBindingForTests(binding);
    await expect(
      compress(pdf, { engine: 'auto', pages: '1-500000000' })
    ).rejects.toThrow('pages goes past the end of the PDF (4 pages)');
    // The huge range was never built.
    expect(binding.compress.mock.calls[0][1]?.pages).toHaveLength(1);
  });

  it('joins inputs and falls back with the bytes of each stream', async () => {
    const { pdf, gs, input } = setup();
    const binding = fakeBinding();
    setNativeBindingForTests(binding);
    const files = () => [pdf, Readable.from([input])];

    const joined = await compress(files(), { engine: 'native' });
    expect(binding.compress.mock.calls[0][0]).toEqual([input, input]);
    expect(joined.originalSize).toBe(2 * input.length);

    binding.compress.mockRejectedValue(new Error('COMPRESS_PDF_NATIVE: no'));
    const result = await compress(files(), { engine: 'auto', gsModule: gs });
    expect(result.engine).toBe('ghostscript');
    expect(result.originalSize).toBe(2 * input.length);
  });

  it('analyzes and splits without Ghostscript', async () => {
    const { dir, pdf } = setup();
    const binding = fakeBinding();
    setNativeBindingForTests(binding);
    const gsModule = path.join(dir, 'there-is-no-gs');

    const found = await analyze(pdf, { engine: 'native', gsModule });
    expect(found).toMatchObject({ pages: 10, fonts: 2, kind: 'vector' });

    const { files } = await split(pdf, {
      engine: 'native',
      gsModule,
      pages: '9-10',
      output: path.join(dir, 'page-%d.pdf'),
    });
    expect(files.map((file) => path.basename(file))).toEqual([
      'page-9.pdf',
      'page-10.pdf',
    ]);
  });
});

describe('engine option', () => {
  it('stays on Ghostscript by default', async () => {
    const { pdf, gs } = setup();
    const binding = fakeBinding();
    setNativeBindingForTests(binding);

    const result = await compress(pdf, { gsModule: gs });

    expect(binding.compress).not.toHaveBeenCalled();
    expect(Buffer.from(result).toString()).toBe(GS_OUT);
    expect(result.engine).toBe('ghostscript');
  });

  it('rejects an unknown engine', async () => {
    const { pdf, gs } = setup();
    await expect(
      // @ts-expect-error testing a runtime value outside the type
      compress(pdf, { gsModule: gs, engine: 'fast' })
    ).rejects.toThrow(/Invalid engine "fast"/);
  });

  it('auto: uses the native engine and maps the preset', async () => {
    const { pdf, gs, input } = setup();
    const binding = fakeBinding();
    setNativeBindingForTests(binding);

    const result = await compress(pdf, {
      gsModule: gs,
      engine: 'auto',
      resolution: 'screen',
      imageQuality: 72,
    });

    expect(Buffer.from(result)).toEqual(NATIVE_OUT);
    expect(result.engine).toBe('native');
    expect(result.originalSize).toBe(input.length);
    expect(result.compressedSize).toBe(NATIVE_OUT.length);
    const [inputs, opts] = binding.compress.mock.calls[0];
    expect(inputs).toEqual([input]);
    expect(opts).toEqual({ dpi: 72, quality: 50 });
  });

  it('auto: falls back to Ghostscript for options the native engine lacks', async () => {
    const { pdf, gs } = setup();
    const binding = fakeBinding();
    setNativeBindingForTests(binding);

    const result = await compress(pdf, {
      gsModule: gs,
      engine: 'auto',
      compatibilityLevel: 1.3,
    });

    expect(binding.compress).not.toHaveBeenCalled();
    expect(result.engine).toBe('ghostscript');
  });

  it('auto: falls back when there is no native binary', async () => {
    const { pdf, gs } = setup();
    setNativeBindingForTests(null);

    const result = await compress(pdf, { gsModule: gs, engine: 'auto' });
    expect(result.engine).toBe('ghostscript');
  });

  it('auto: falls back when the input is over nativeMaxBytes', async () => {
    const { pdf, gs } = setup();
    const binding = fakeBinding();
    setNativeBindingForTests(binding);

    const result = await compress(pdf, {
      gsModule: gs,
      engine: 'auto',
      nativeMaxBytes: 4,
    });

    expect(binding.compress).not.toHaveBeenCalled();
    expect(result.engine).toBe('ghostscript');
  });

  it('auto: falls back on an encrypted PDF, reusing the bytes of a stream', async () => {
    const { gs, input } = setup();
    const binding = fakeBinding(async () => {
      throw new Error('COMPRESS_PDF_ENCRYPTED: encrypted PDF');
    });
    setNativeBindingForTests(binding);

    // A stream can be read once: the fallback must not read it again.
    const result = await compress(Readable.from([input]), {
      gsModule: gs,
      engine: 'auto',
    });

    expect(binding.compress).toHaveBeenCalledOnce();
    expect(result.engine).toBe('ghostscript');
    expect(Buffer.from(result).toString()).toBe(GS_OUT);
  });

  it('compresses a stream without writing it to a temp file', async () => {
    const { input } = setup();
    const binding = fakeBinding();
    setNativeBindingForTests(binding);
    const writeFile = vi.spyOn(fs.promises, 'writeFile');
    try {
      await compress(Readable.from([input]), { engine: 'native' });
      expect(writeFile).not.toHaveBeenCalled();
    } finally {
      writeFile.mockRestore();
    }
    expect(binding.compress.mock.calls[0][0]).toEqual([input]);
  });

  it('native: throws instead of falling back', async () => {
    const { pdf, gs } = setup();
    setNativeBindingForTests(fakeBinding());

    await expect(
      compress(pdf, { gsModule: gs, engine: 'native', pdfa: '2b' })
    ).rejects.toThrow(/native engine cannot compress: pdfa/);
  });

  it('native: surfaces an engine error', async () => {
    const { pdf, gs } = setup();
    setNativeBindingForTests(
      fakeBinding(async () => {
        throw new Error('COMPRESS_PDF_NATIVE: load: bad xref');
      })
    );

    await expect(
      compress(pdf, { gsModule: gs, engine: 'native' })
    ).rejects.toThrow(/Native compression failed: COMPRESS_PDF_NATIVE/);
  });

  it('writes to output and keeps the original when it is smaller', async () => {
    const { dir, gs } = setup();
    const tiny = Buffer.from('%PDF\n');
    const pdf = path.join(dir, 'tiny.pdf');
    fs.writeFileSync(pdf, tiny);
    setNativeBindingForTests(fakeBinding());
    const output = path.join(dir, 'out.pdf');

    const result = await compress(pdf, {
      gsModule: gs,
      engine: 'auto',
      output,
      returnOriginalIfLarger: true,
    });

    expect(result.output).toBe(output);
    expect(result.engine).toBe('native');
    expect(fs.readFileSync(output)).toEqual(tiny);
    expect(result.compressedSize).toBe(tiny.length);
  });

  it('does not mutate a Buffer passed in when returning the original', async () => {
    const { gs } = setup();
    const tiny = Buffer.from('%PDF\n');
    setNativeBindingForTests(fakeBinding());

    const result = await compress(tiny, {
      gsModule: gs,
      engine: 'auto',
      returnOriginalIfLarger: true,
    });

    expect(result).not.toBe(tiny);
    expect(Buffer.from(result)).toEqual(tiny);
    expect((tiny as Buffer & { engine?: string }).engine).toBeUndefined();
  });

  it('rejects on timeout while the native task is still running', async () => {
    const { pdf, gs } = setup();
    setNativeBindingForTests(
      fakeBinding(
        () =>
          new Promise((resolve) => {
            setTimeout(
              () =>
                resolve({
                  data: NATIVE_OUT,
                  stats: {
                    byteDeduped: 0,
                    pixelDeduped: 0,
                    imagesTotal: 0,
                    recompressed: 0,
                  },
                }),
              200
            );
          })
      )
    );

    await expect(
      compress(pdf, { gsModule: gs, engine: 'native', timeout: 20 })
    ).rejects.toThrow(/timed out after 20 ms/);
  });

  describe('limits and cancellation', () => {
    const never = (): Promise<never> => new Promise(() => {});

    it.each([NaN, 0, -1, Infinity])(
      'rejects nativeMaxBytes %s',
      async (nativeMaxBytes) => {
        const { pdf, gs } = setup();
        await expect(
          compress(pdf, { gsModule: gs, engine: 'auto', nativeMaxBytes })
        ).rejects.toThrow(/nativeMaxBytes must be a positive number/);
      }
    );

    it('applies the default timeout when none is given', async () => {
      const { input } = setup();
      setNativeBindingForTests(fakeBinding(never));
      vi.useFakeTimers();
      try {
        const run = expect(
          compress(input, { engine: 'native' })
        ).rejects.toThrow(/timed out after 120000 ms/);
        await vi.advanceTimersByTimeAsync(120_000);
        await run;
      } finally {
        vi.useRealTimers();
      }
    });

    it('times out while waiting for memory, before reading the file', async () => {
      const { pdf } = setup();
      const binding = fakeBinding();
      setNativeBindingForTests(binding);
      const pool = nativeSemaphore();
      const release = await pool.acquire(pool.capacity);
      const readFile = vi.spyOn(fs.promises, 'readFile');
      try {
        await expect(
          compress(pdf, { engine: 'native', timeout: 30 })
        ).rejects.toThrow(/timed out after 30 ms/);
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
        const { pdf } = setup();
        const binding = fakeBinding(never);
        setNativeBindingForTests(binding);
        const pool = nativeSemaphore();
        const release =
          moment === 'while waiting'
            ? await pool.acquire(pool.capacity)
            : undefined;
        const controller = new AbortController();
        if (moment === 'before') controller.abort();

        const run = compress(pdf, {
          engine: 'auto',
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
      const { pdf } = setup();
      setNativeBindingForTests(
        fakeBinding(() => {
          throw new Error('Value is not an AbortSignal');
        })
      );

      await expect(compress(pdf, { engine: 'native' })).rejects.toBeInstanceOf(
        CompressPdfError
      );
      expect(nativeSemaphore().inUse).toBe(0);
    });

    it('never hands the signal of the caller to the addon', async () => {
      const { pdf } = setup();
      const binding = fakeBinding();
      setNativeBindingForTests(binding);
      const { signal } = new AbortController();
      const onabort = vi.fn();
      signal.onabort = onabort;

      await compress(pdf, { engine: 'native', signal });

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
});

const realBinary = path.resolve(__dirname, '..', 'native', nativeBindingName());

const example = (name: string): string =>
  path.resolve(__dirname, '..', 'examples', name);

describe.skipIf(!fs.existsSync(realBinary))('real native binary', () => {
  it('compresses the example PDF as much as Ghostscript, keeping its text', async () => {
    const file = example('A17_FlightPlan.pdf');
    const original = await parsePDF({ data: fs.readFileSync(file) });

    const result = await compress(file, { engine: 'native' });

    expect(result.engine).toBe('native');
    expect(result.subarray(0, 5).toString()).toBe('%PDF-');
    // Ghostscript needs about 35 s for 0.39 of the original.
    expect(result.compressionRatio).toBeLessThan(0.42);
    const parsed = await parsePDF({ data: result });
    expect(parsed.numpages).toBe(original.numpages);
    expect(parsed.text).toBe(original.text);
  }, 60000);

  it('opens a protected PDF, picks pages and protects the result', async () => {
    const pdfPassword = 'a17';
    const options = { engine: 'native', pdfPassword, pages: '5,1-2' } as const;
    const file = example('A17_FlightPlan-protected.pdf');

    const locked = await compress(file, options);
    await expect(parsePDF({ data: locked })).rejects.toThrow();
    const read = await parsePDF({ data: locked, password: pdfPassword });
    expect(read.numpages).toBe(3);

    const open = await compress(file, {
      ...options,
      removePasswordAfterCompression: true,
    });
    expect((await parsePDF({ data: open })).numpages).toBe(3);
  });

  it('auto: leaves a wrong password to Ghostscript', async () => {
    const { dir } = setup();
    const result = await compress(example('A17_FlightPlan-protected.pdf'), {
      engine: 'auto',
      pdfPassword: 'wrong',
      gsModule: writeFakeGs(dir, GS_OUT),
    });
    expect(result.engine).toBe('ghostscript');
  });

  it('joins files and reports what is in them', async () => {
    const engine = 'native';
    const part = await compress(example('A17_FlightPlan.pdf'), {
      engine,
      pages: '1-3',
      setMetadata: { title: 'Relatório ção' },
    });
    const joined = await compress([part, part], { engine });
    expect(await analyze(joined, { engine })).toMatchObject({
      pages: 6,
      kind: 'scanned',
    });
  });

  it('leaves the thread pool of Node free while it works', async () => {
    const file = example('A17_FlightPlan.pdf');
    const bytes = fs.readFileSync(file);
    const binding = loadNativeBinding();
    // As many jobs as the pool has threads. If they ran there, the file
    // lookup could only finish after one of them.
    // A few pages are enough: each job still parses the whole file.
    const pages = Array.from({ length: 20 }, (_, index) => index + 1);
    const jobs = Array.from({ length: 4 }, () =>
      binding!
        .compress([bytes], { dpi: 100, quality: 60, pages })
        .then(() => 'job')
    );
    const lookup = fs.promises.stat(file).then(() => 'lookup');

    expect(await Promise.race([...jobs, lookup])).toBe('lookup');
    await Promise.all(jobs);
  }, 60000);
});
