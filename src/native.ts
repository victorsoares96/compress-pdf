import fs from 'fs';
import os from 'os';
import path from 'path';
import { createRequire } from 'module';
import { ByteSemaphore } from './byte-semaphore';
import { holdPdf } from './pdf-source';
import {
  CompressPdfError,
  type CompressFileResult,
  type CompressResult,
  type Engine,
  type Options,
  type PdfSource,
  type Resolution,
  type ResolutionSetting,
} from './types';

/** Shape of the napi-rs addon built from `native/`. */
export type NativeBinding = {
  compress(
    input: Buffer,
    options?: {
      dpi?: number;
      quality?: number;
      memoryBudgetMb?: number;
      lossless?: boolean;
    },
    signal?: AbortSignal
  ): Promise<{
    data: Buffer;
    stats: {
      byteDeduped: number;
      pixelDeduped: number;
      imagesTotal: number;
      recompressed: number;
    };
  }>;
};

export const DEFAULT_NATIVE_MAX_BYTES = 100 * 1024 * 1024;

/**
 * JPEG quality per preset. `ebook` = 60 matches Ghostscript's /ebook PSNR on
 * the image-heavy benchmark sample; the others keep the same spacing.
 * Presets missing here (`prepress`, `default`) stay on Ghostscript: they
 * also change color and font handling the native engine does not do.
 */
const PRESET_QUALITY: Partial<Record<Resolution, number>> = {
  screen: 50,
  ebook: 60,
  printer: 80,
};

/**
 * Peak memory of the native engine is about 1.5-3x the input (the whole
 * document is held in memory). Reserve 3x per call.
 */
const MEMORY_PER_INPUT_BYTE = 3;

const DEFAULT_NATIVE_MEMORY_MB = 1024;

function libcSuffix(): string {
  if (os.platform() !== 'linux') return '';
  const report = process.report?.getReport() as
    | { header?: { glibcVersionRuntime?: string } }
    | undefined;
  return report?.header?.glibcVersionRuntime ? '-gnu' : '-musl';
}

/** File name of the addon for this platform, as `native:build` writes it. */
export function nativeBindingName(): string {
  return `compress-pdf-native.${process.platform}-${process.arch}${libcSuffix()}.node`;
}

let cachedBinding: NativeBinding | null | undefined;

/**
 * The addon for this platform, or null when none is installed.
 * `COMPRESS_PDF_NATIVE_PATH` points at a specific `.node` file.
 */
export function loadNativeBinding(): NativeBinding | null {
  if (cachedBinding !== undefined) return cachedBinding;
  const candidate =
    process.env.COMPRESS_PDF_NATIVE_PATH ??
    path.resolve(__dirname, '..', 'native', nativeBindingName());
  cachedBinding = null;
  if (fs.existsSync(candidate)) {
    try {
      cachedBinding = createRequire(__filename)(candidate) as NativeBinding;
    } catch {
      cachedBinding = null;
    }
  }
  return cachedBinding;
}

/** For tests: replace or forget the loaded addon. */
export function setNativeBindingForTests(
  binding: NativeBinding | null | undefined
): void {
  cachedBinding = binding;
}

let semaphore: ByteSemaphore | undefined;

/**
 * Process-wide cap on memory reserved by native compressions running at
 * once. `COMPRESS_PDF_NATIVE_MEMORY_MB` sets it; default 1024.
 */
export function nativeSemaphore(): ByteSemaphore {
  if (!semaphore) {
    const fromEnv = Number(process.env.COMPRESS_PDF_NATIVE_MEMORY_MB);
    const mb =
      Number.isFinite(fromEnv) && fromEnv > 0
        ? fromEnv
        : DEFAULT_NATIVE_MEMORY_MB;
    semaphore = new ByteSemaphore(mb * 1024 * 1024);
  }
  return semaphore;
}

/** For tests: drop the shared semaphore so the next call rebuilds it. */
export function resetNativeSemaphoreForTests(): void {
  semaphore = undefined;
}

/**
 * Why these options cannot use the native engine, or undefined if they can.
 * Pure: looks only at the options and the number of inputs.
 */
export function nativeBlocker(
  options: Options,
  inputCount: number
): string | undefined {
  if (inputCount !== 1) return 'more than one input';
  if (options.pdfa) return 'pdfa';
  if (options.pdfPassword) return 'pdfPassword';
  if (options.pages !== undefined) return 'pages';
  if (options.targetSize !== undefined) return 'targetSize';
  if (options.stripMetadata) return 'stripMetadata';
  if (options.sanitize) return 'sanitize';
  if (options.setMetadata) return 'setMetadata';
  if (options.compatibilityLevel !== undefined) return 'compatibilityLevel';
  const resolution: ResolutionSetting = options.resolution ?? 'ebook';
  if (resolution === 'auto' || PRESET_QUALITY[resolution] === undefined) {
    return `resolution ${resolution}`;
  }
  return undefined;
}

type NativeRun = {
  inputs: readonly PdfSource[];
  options: Options;
  engine: Exclude<Engine, 'ghostscript'>;
  resolution: ResolutionSetting;
  imageQuality: number;
  startTime: number;
};

/**
 * `done`: the native engine produced the result.
 * `fallback`: use Ghostscript. `source` replaces the input when the original
 * was a stream the native path already read.
 */
export type NativeOutcome =
  | { kind: 'done'; result: (Buffer & CompressResult) | CompressFileResult }
  | { kind: 'fallback'; reason: string; source?: Buffer };

function fail(engine: NativeRun['engine'], reason: string): NativeOutcome {
  if (engine === 'native') {
    throw new CompressPdfError(`native engine cannot compress: ${reason}`);
  }
  return { kind: 'fallback', reason };
}

async function readInput(
  source: PdfSource,
  maxBytes: number
): Promise<{ bytes?: Buffer; size: number }> {
  if (typeof source === 'string') {
    if (!fs.existsSync(source)) {
      throw new CompressPdfError(`File not found: ${source}`);
    }
    const { size } = await fs.promises.stat(source);
    if (size > maxBytes) return { size };
    return { bytes: await fs.promises.readFile(source), size };
  }
  if (Buffer.isBuffer(source)) return { bytes: source, size: source.length };
  if (source instanceof Uint8Array) {
    const bytes = Buffer.from(
      source.buffer,
      source.byteOffset,
      source.byteLength
    );
    return { bytes, size: bytes.length };
  }
  if (source instanceof ArrayBuffer) {
    const bytes = Buffer.from(source);
    return { bytes, size: bytes.length };
  }
  // Streams can be read once: read them here and hand the bytes to
  // Ghostscript if the native engine says no.
  const held = await holdPdf(source);
  try {
    const bytes = await fs.promises.readFile(held.filePath);
    return { bytes, size: bytes.length };
  } finally {
    if (held.temp) await fs.promises.unlink(held.filePath).catch(() => {});
  }
}

function withTimeout<T>(
  task: Promise<T>,
  timeout: number | undefined,
  signal: AbortSignal | undefined
): Promise<T> {
  if (!timeout && !signal) return task;
  return new Promise<T>((resolve, reject) => {
    let timer: NodeJS.Timeout | undefined;
    let onAbort = (): void => {};
    const cleanup = (): void => {
      if (timer) clearTimeout(timer);
      signal?.removeEventListener('abort', onAbort);
    };
    // The native task keeps running in the background: it cannot be
    // interrupted. Its memory reservation is released when it really ends.
    onAbort = (): void => {
      cleanup();
      reject(new CompressPdfError('Native compression was aborted.'));
    };
    if (timeout) {
      timer = setTimeout(() => {
        cleanup();
        reject(
          new CompressPdfError(
            `Native compression timed out after ${timeout} ms.`
          )
        );
      }, timeout);
    }
    if (signal?.aborted) {
      onAbort();
      return;
    }
    signal?.addEventListener('abort', onAbort, { once: true });
    task.then(
      (value) => {
        cleanup();
        resolve(value);
      },
      (error: unknown) => {
        cleanup();
        reject(error);
      }
    );
  });
}

function finishResult(
  original: Buffer,
  compressed: Buffer,
  options: Options,
  startTime: number
):
  | Promise<(Buffer & CompressResult) | CompressFileResult>
  | (Buffer & CompressResult) {
  const useOriginal =
    options.returnOriginalIfLarger === true &&
    compressed.length >= original.length;
  const chosen = useOriginal ? original : compressed;
  const originalSize = original.length;
  const compressedSize = chosen.length;
  const meta = {
    originalSize,
    compressedSize,
    compressionRatio: originalSize > 0 ? compressedSize / originalSize : 0,
    duration: Date.now() - startTime,
    engine: 'native' as const,
  };

  if (typeof options.output === 'string' && options.output.length > 0) {
    const output = path.resolve(options.output);
    return fs.promises
      .writeFile(output, chosen)
      .then(() => ({ ...meta, output }));
  }

  // Copy when returning the caller's own buffer, so attaching metadata
  // never mutates their object.
  const result = useOriginal ? Buffer.from(chosen) : chosen;
  Object.defineProperties(result, {
    originalSize: { value: meta.originalSize, enumerable: false },
    compressedSize: { value: meta.compressedSize, enumerable: false },
    compressionRatio: { value: meta.compressionRatio, enumerable: false },
    duration: { value: meta.duration, enumerable: false },
    engine: { value: meta.engine, enumerable: false },
  });
  return result as Buffer & CompressResult;
}

/**
 * Try the native engine. Throws only in `native` mode or on errors that
 * Ghostscript would hit too (missing file, abort, timeout).
 */
export async function compressNative(run: NativeRun): Promise<NativeOutcome> {
  const { options, engine } = run;
  const blocker = nativeBlocker(
    { ...options, resolution: run.resolution },
    run.inputs.length
  );
  if (blocker) return fail(engine, blocker);

  const binding = loadNativeBinding();
  if (!binding)
    return fail(engine, `no native binary (${nativeBindingName()})`);

  // The size cap routes big files to Ghostscript in `auto`; forcing
  // `native` means the caller accepts the memory cost.
  const maxBytes =
    engine === 'auto'
      ? (options.nativeMaxBytes ?? DEFAULT_NATIVE_MAX_BYTES)
      : Infinity;
  const { bytes, size } = await readInput(run.inputs[0], maxBytes);
  if (!bytes || size > maxBytes) {
    return {
      kind: 'fallback',
      reason: `input of ${size} bytes over nativeMaxBytes ${maxBytes}`,
      source: bytes,
    };
  }
  if (bytes.length === 0) {
    throw new CompressPdfError('the PDF is empty');
  }

  const release = await nativeSemaphore().acquire(
    bytes.length * MEMORY_PER_INPUT_BYTE,
    options.signal
  );
  const task = binding
    .compress(
      bytes,
      {
        dpi: run.imageQuality,
        quality: PRESET_QUALITY[run.resolution as Resolution],
      },
      options.signal
    )
    .finally(release);

  let data: Buffer;
  try {
    ({ data } = await withTimeout(task, options.timeout, options.signal));
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    const engineRefused =
      message.startsWith('COMPRESS_PDF_ENCRYPTED') ||
      message.startsWith('COMPRESS_PDF_NATIVE');
    if (engineRefused && engine === 'auto') {
      return { kind: 'fallback', reason: message, source: bytes };
    }
    if (error instanceof CompressPdfError) throw error;
    throw new CompressPdfError(`Native compression failed: ${message}`, error);
  }

  return {
    kind: 'done',
    result: await finishResult(bytes, data, options, run.startTime),
  };
}
