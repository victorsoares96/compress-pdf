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
    }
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

let cachedLibcSuffix: string | undefined;

/** Cached: a diagnostic report is slow and blocks the event loop. */
function libcSuffix(): string {
  if (os.platform() !== 'linux') return '';
  if (cachedLibcSuffix === undefined) {
    const report = process.report?.getReport() as {
      header?: { glibcVersionRuntime?: string };
    };
    cachedLibcSuffix = report?.header?.glibcVersionRuntime ? '-gnu' : '-musl';
  }
  return cachedLibcSuffix;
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
  /** Milliseconds for reading, waiting and compressing. 0 means no limit. */
  timeout: number;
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

type NativeInput = {
  size: number;
  /** Load the bytes. A path is read only here, after memory is reserved. */
  read(): Promise<Buffer>;
  /** Bytes already in memory, for the Ghostscript fallback. */
  bytes?: Buffer;
};

async function openInput(source: PdfSource): Promise<NativeInput> {
  if (typeof source === 'string') {
    if (!fs.existsSync(source)) {
      throw new CompressPdfError(`File not found: ${source}`);
    }
    const { size } = await fs.promises.stat(source);
    return { size, read: () => fs.promises.readFile(source) };
  }

  let bytes: Buffer;
  if (Buffer.isBuffer(source)) {
    bytes = source;
  } else if (source instanceof Uint8Array) {
    bytes = Buffer.from(source.buffer, source.byteOffset, source.byteLength);
  } else if (source instanceof ArrayBuffer) {
    bytes = Buffer.from(source);
  } else {
    // Streams can be read once: read them here and hand the bytes to
    // Ghostscript if the native engine says no.
    const held = await holdPdf(source);
    try {
      bytes = held.bytes ?? (await fs.promises.readFile(held.filePath));
    } finally {
      if (held.temp) {
        await fs.promises.unlink(held.filePath).catch(() => undefined);
      }
    }
  }
  return { size: bytes.length, bytes, read: async () => bytes };
}

type Deadline = {
  /** Aborts on the caller's signal or on the timeout. */
  signal: AbortSignal;
  /** Settle like `task`, or reject as soon as the deadline aborts. */
  race<T>(task: Promise<T>): Promise<T>;
  close(): void;
};

/**
 * One time limit and one abort signal for the whole native run. The signal's
 * reason is always a CompressPdfError.
 */
function openDeadline(timeout: number, user?: AbortSignal): Deadline {
  const controller = new AbortController();
  const { signal } = controller;
  const onUserAbort = (): void => {
    controller.abort(new CompressPdfError('Native compression was aborted.'));
  };
  if (user?.aborted) onUserAbort();
  else user?.addEventListener('abort', onUserAbort, { once: true });
  const timer =
    timeout > 0
      ? setTimeout(() => {
          controller.abort(
            new CompressPdfError(
              `Native compression timed out after ${timeout} ms.`
            )
          );
        }, timeout)
      : undefined;

  return {
    signal,
    race<T>(task: Promise<T>): Promise<T> {
      return new Promise<T>((resolve, reject) => {
        const onAbort = (): void => {
          reject(signal.reason);
        };
        if (signal.aborted) onAbort();
        else signal.addEventListener('abort', onAbort, { once: true });
        // Always attached, so a late failure is never an unhandled rejection.
        task.then(resolve, reject).finally(() => {
          signal.removeEventListener('abort', onAbort);
        });
      });
    },
    close(): void {
      if (timer) clearTimeout(timer);
      user?.removeEventListener('abort', onUserAbort);
    },
  };
}

/**
 * Memory to reserve for an input. The floor keeps many tiny files from
 * running more native jobs at once than the machine has cores.
 */
function reservation(size: number, capacity: number): number {
  return Math.max(
    size * MEMORY_PER_INPUT_BYTE,
    capacity / os.availableParallelism()
  );
}

/**
 * Reserve memory, load the input and compress it. The reservation is held
 * until the work really ends: a running native job cannot be interrupted.
 */
async function runReserved(
  binding: NativeBinding,
  input: NativeInput,
  settings: { dpi: number; quality?: number },
  signal: AbortSignal
): Promise<{ bytes: Buffer; data?: Buffer; refused?: string }> {
  const pool = nativeSemaphore();
  const release = await pool.acquire(
    reservation(input.size, pool.capacity),
    signal
  );
  try {
    const bytes = await input.read();
    signal.throwIfAborted();
    if (bytes.length === 0) {
      throw new CompressPdfError('the PDF is empty');
    }
    try {
      const { data } = await binding.compress(bytes, settings);
      return { bytes, data };
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      if (
        message.startsWith('COMPRESS_PDF_ENCRYPTED') ||
        message.startsWith('COMPRESS_PDF_NATIVE')
      ) {
        return { bytes, refused: message };
      }
      throw error;
    }
  } finally {
    release();
  }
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
  const deadline = openDeadline(run.timeout, options.signal);
  try {
    deadline.signal.throwIfAborted();
    const input = await deadline.race(openInput(run.inputs[0]));
    if (input.size > maxBytes) {
      return {
        kind: 'fallback',
        reason: `input of ${input.size} bytes over nativeMaxBytes ${maxBytes}`,
        source: input.bytes,
      };
    }

    const { bytes, data, refused } = await deadline.race(
      runReserved(
        binding,
        input,
        {
          dpi: run.imageQuality,
          quality: PRESET_QUALITY[run.resolution as Resolution],
        },
        deadline.signal
      )
    );
    if (!data) {
      const reason = refused ?? 'no output';
      if (engine === 'auto') {
        return { kind: 'fallback', reason, source: bytes };
      }
      throw new CompressPdfError(`Native compression failed: ${reason}`);
    }

    return {
      kind: 'done',
      result: await finishResult(bytes, data, options, run.startTime),
    };
  } catch (error) {
    if (error instanceof CompressPdfError) throw error;
    const message = error instanceof Error ? error.message : String(error);
    throw new CompressPdfError(`Native compression failed: ${message}`, error);
  } finally {
    deadline.close();
  }
}
