import fs from 'fs';
import os from 'os';
import path from 'path';
import { Readable } from 'stream';
import { afterEach, describe, expect, it, vi } from 'vitest';
import compress from '../src/compress';
import { CompressPdfError } from '../src/types';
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

function fakeBinding(
  impl?: NativeBinding['compress']
): NativeBinding & { compress: ReturnType<typeof vi.fn> } {
  return {
    compress: vi.fn(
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
  it('accepts the default options for one input', () => {
    expect(nativeBlocker({}, 1)).toBeUndefined();
    expect(nativeBlocker({ resolution: 'screen' }, 1)).toBeUndefined();
    expect(nativeBlocker({ resolution: 'printer' }, 1)).toBeUndefined();
  });

  it.each([
    [{ pdfa: '2b' as const }, 'pdfa'],
    [{ pdfPassword: 'x' }, 'pdfPassword'],
    [{ pages: '1-2' }, 'pages'],
    [{ targetSize: 1000 }, 'targetSize'],
    [{ stripMetadata: true }, 'stripMetadata'],
    [{ sanitize: true }, 'sanitize'],
    [{ setMetadata: { title: 't' } }, 'setMetadata'],
    [{ compatibilityLevel: 1.5 }, 'compatibilityLevel'],
    [{ resolution: 'auto' as const }, 'resolution auto'],
    [{ resolution: 'prepress' as const }, 'resolution prepress'],
    [{ resolution: 'default' as const }, 'resolution default'],
  ])('sends %o to Ghostscript', (options, reason) => {
    expect(nativeBlocker(options, 1)).toBe(reason);
  });

  it('sends more than one input to Ghostscript', () => {
    expect(nativeBlocker({}, 2)).toBe('more than one input');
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
    const [bytes, opts] = binding.compress.mock.calls[0];
    expect(Buffer.from(bytes)).toEqual(input);
    expect(opts).toEqual({ dpi: 72, quality: 50 });
  });

  it('auto: falls back to Ghostscript for options the native engine lacks', async () => {
    const { pdf, gs } = setup();
    const binding = fakeBinding();
    setNativeBindingForTests(binding);

    const result = await compress(pdf, {
      gsModule: gs,
      engine: 'auto',
      stripMetadata: true,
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
    expect(Buffer.from(binding.compress.mock.calls[0][0])).toEqual(input);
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

describe.skipIf(!fs.existsSync(realBinary))('real native binary', () => {
  it('compresses the example PDF and keeps every page', async () => {
    const example = path.resolve(
      __dirname,
      '..',
      'examples',
      'A17_FlightPlan.pdf'
    );
    const original = await parsePDF({ data: fs.readFileSync(example) });

    const result = await compress(example, { engine: 'native' });

    expect(result.engine).toBe('native');
    expect(result.subarray(0, 5).toString()).toBe('%PDF-');
    expect(result.compressedSize).toBeLessThanOrEqual(result.originalSize);
    const parsed = await parsePDF({ data: result });
    expect(parsed.numpages).toBe(original.numpages);
  });

  it('auto: falls back to Ghostscript on an encrypted PDF', async () => {
    // Load the real addon: it reports the file as encrypted.
    setNativeBindingForTests(undefined);
    const protectedPdf = path.resolve(
      __dirname,
      '..',
      'examples',
      'A17_FlightPlan-protected.pdf'
    );
    const { dir } = setup();
    const result = await compress(protectedPdf, {
      engine: 'auto',
      gsModule: writeFakeGs(dir, GS_OUT),
    });
    expect(result.engine).toBe('ghostscript');
  });

  it('leaves the thread pool of Node free while it works', async () => {
    const example = path.resolve(__dirname, '../examples/A17_FlightPlan.pdf');
    const bytes = fs.readFileSync(example);
    const binding = loadNativeBinding();
    // As many jobs as the pool has threads. If they ran there, the file
    // lookup could only finish after one of them.
    const jobs = Array.from({ length: 4 }, () =>
      binding!.compress(bytes, { dpi: 100, quality: 60 }).then(() => 'job')
    );
    const lookup = fs.promises.stat(example).then(() => 'lookup');

    expect(await Promise.race([...jobs, lookup])).toBe('lookup');
    await Promise.all(jobs);
  });
});
