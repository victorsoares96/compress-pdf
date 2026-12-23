import fs from 'fs';
import os from 'os';
import path from 'path';
import { createRequire } from 'module';
import { ByteSemaphore } from './byte-semaphore';
import { assertPagesWithin, expandPages, farthestPageIn } from './pages';
import { bytesFrom } from './pdf-source';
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

type NativeSettings = {
  dpi?: number;
  quality?: number;
  memoryBudgetMb?: number;
  lossless?: boolean;
  keepResolution?: boolean;
  password?: string;
  keepPassword?: boolean;
  compatibilityLevel?: number;
  pages?: number[];
  stripMetadata?: boolean;
  sanitize?: boolean;
  title?: string;
  author?: string;
  subject?: string;
  keywords?: string;
  embeddedFontsOnly?: boolean;
};

export type NativeAnalysis = {
  pages: number;
  images: number;
  fonts: number;
  maxImageDpi?: number | null;
};

/** Shape of the napi-rs addon built from `native/`. */
export type NativeBinding = {
  compress(
    inputs: Buffer[],
    options?: NativeSettings
  ): Promise<{
    data: Buffer;
    stats: {
      byteDeduped: number;
      pixelDeduped: number;
      imagesTotal: number;
      recompressed: number;
    };
  }>;
  analyze(input: Buffer, password?: string): Promise<NativeAnalysis>;
};

export const DEFAULT_NATIVE_MAX_BYTES = 100 * 1024 * 1024;

/**
 * JPEG quality per preset. `ebook` = 60 matches Ghostscript's /ebook PSNR on
 * the image-heavy benchmark sample; the others keep the same spacing.
 */
const PRESET_QUALITY: Record<Resolution, number> = {
  screen: 50,
  ebook: 60,
  printer: 80,
  prepress: 90,
  default: 90,
};

/** Oldest version the addon writes: JBIG2 images need PDF 1.4. */
const MIN_COMPATIBILITY_LEVEL = 1.4;

/** No real PDF has more pages; a longer list is not worth building. */
const MAX_PAGES = 1_000_000;

/** Steps down from the caller's settings when looking for `targetSize`. */
const TARGET_SIZE_STEPS = [
  { dpi: 100, quality: 50 },
  { dpi: 72, quality: 50 },
  { dpi: 72, quality: 40 },
  { dpi: 50, quality: 40 },
  { dpi: 50, quality: 30 },
];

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
 * Pure: looks only at the options.
 */
export function nativeBlocker(options: Options): string | undefined {
  if (options.pdfa) return 'pdfa';
  if (
    options.compatibilityLevel !== undefined &&
    options.compatibilityLevel < MIN_COMPATIBILITY_LEVEL
  ) {
    return `compatibilityLevel under ${MIN_COMPATIBILITY_LEVEL}`;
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
  /** Preset for `resolution: 'auto'`, once the PDF is known. */
  presetFor(found: NativeAnalysis): Resolution;
};

/**
 * `done`: the native engine produced the result.
 * `fallback`: use Ghostscript. `sources` replaces the inputs: a stream that
 * the native path already read comes back as bytes.
 */
export type NativeOutcome =
  | { kind: 'done'; result: (Buffer & CompressResult) | CompressFileResult }
  | { kind: 'fallback'; reason: string; sources?: PdfSource[] };

function fail(
  engine: NativeRun['engine'],
  reason: string
): { kind: 'fallback'; reason: string } {
  if (engine === 'native') {
    throw new CompressPdfError(`native engine cannot compress: ${reason}`);
  }
  return { kind: 'fallback', reason };
}

type NativeInput = {
  size: number;
  /** Load the bytes. A path is read only here, after memory is reserved. */
  read(): Promise<Buffer>;
  /** What Ghostscript should get instead: a stream can be read only once. */
  source: PdfSource;
};

async function openInput(source: PdfSource): Promise<NativeInput> {
  if (typeof source === 'string') {
    if (!fs.existsSync(source)) {
      throw new CompressPdfError(`File not found: ${source}`);
    }
    const { size } = await fs.promises.stat(source);
    return { size, source, read: () => fs.promises.readFile(source) };
  }

  // Streams can be read once: Ghostscript gets these bytes if the native
  // engine says no.
  const bytes = await bytesFrom(source);
  return { size: bytes.length, source: bytes, read: async () => bytes };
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

/** Errors of the addon that leave Ghostscript a chance. */
function refusal(error: unknown): string | undefined {
  const message = error instanceof Error ? error.message : String(error);
  return /^COMPRESS_PDF_(ENCRYPTED|NATIVE)/.test(message) ? message : undefined;
}

/**
 * Reserve memory, load the inputs and work on them. The reservation is held
 * until the work really ends: a running native job cannot be interrupted.
 */
async function runReserved<T>(
  inputs: readonly NativeInput[],
  signal: AbortSignal,
  work: (bytes: Buffer[]) => Promise<T>
): Promise<{ done: T } | { refused: string }> {
  const pool = nativeSemaphore();
  const size = inputs.reduce((total, input) => total + input.size, 0);
  const release = await pool.acquire(reservation(size, pool.capacity), signal);
  try {
    const bytes = await Promise.all(inputs.map((input) => input.read()));
    signal.throwIfAborted();
    if (bytes.some((file) => file.length === 0)) {
      throw new CompressPdfError('the PDF is empty');
    }
    try {
      return { done: await work(bytes) };
    } catch (error) {
      const refused = refusal(error);
      if (refused !== undefined) return { refused };
      throw error;
    }
  } finally {
    release();
  }
}

/** Page numbers for the addon. The engine checks them against the PDF. */
function pageNumbers(list: string): number[] {
  // A page far past any PDF is enough to get the page count back.
  const farthest = farthestPageIn(list);
  return farthest > MAX_PAGES ? [MAX_PAGES] : expandPages(list);
}

/** Everything but resolution and quality. */
function documentSettings(options: Options): NativeSettings {
  const { pdfPassword, setMetadata } = options;
  return {
    ...(pdfPassword && {
      password: pdfPassword,
      keepPassword: options.removePasswordAfterCompression !== true,
    }),
    ...(options.compatibilityLevel !== undefined && {
      compatibilityLevel: options.compatibilityLevel,
    }),
    ...(options.pages !== undefined && { pages: pageNumbers(options.pages) }),
    ...(options.stripMetadata && { stripMetadata: true }),
    ...(options.sanitize && { sanitize: true }),
    ...(setMetadata && {
      title: setMetadata.title,
      author: setMetadata.author,
      subject: setMetadata.subject,
      keywords: setMetadata.keywords,
    }),
  };
}

/** Image settings to try, in order. One entry unless `targetSize` is set. */
function imageAttempts(
  preset: Resolution,
  dpi: number,
  targetSize: number | undefined
): NativeSettings[] {
  const quality = PRESET_QUALITY[preset];
  const first: NativeSettings = { dpi, quality };
  // Like Ghostscript: `default` does not shrink images, and `prepress` is for
  // print, where a font missing from the file is not acceptable.
  if (preset === 'default') first.keepResolution = true;
  if (preset === 'prepress') first.embeddedFontsOnly = true;
  if (targetSize === undefined) return [first];
  const smaller = TARGET_SIZE_STEPS.filter(
    (step) =>
      step.quality <= quality &&
      (preset === 'default' || step.dpi <= dpi) &&
      (step.dpi !== dpi || step.quality !== quality)
  );
  return [
    first,
    ...smaller.map((step) => ({ ...first, ...step, keepResolution: false })),
  ];
}

type Compressed = {
  data: Buffer;
  /** Bytes of all inputs together. */
  originalSize: number;
  /** The first input: the only one, when it can be returned instead. */
  original: Buffer;
};

async function compressBytes(
  binding: NativeBinding,
  bytes: Buffer[],
  run: NativeRun,
  signal: AbortSignal
): Promise<Compressed> {
  const { options } = run;
  let preset = run.resolution;
  if (preset === 'auto') {
    preset = run.presetFor(
      await binding.analyze(bytes[0], options.pdfPassword || undefined)
    );
  }
  const shared = documentSettings(options);
  const attempts = imageAttempts(preset, run.imageQuality, options.targetSize);
  let smallest: Buffer | undefined;
  // One after another: the first result that fits ends the search.
  /* eslint-disable no-await-in-loop */
  for (let index = 0; index < attempts.length; index += 1) {
    signal.throwIfAborted();
    const { data } = await binding.compress(bytes, {
      ...shared,
      ...attempts[index],
    });
    if (!smallest || data.length < smallest.length) smallest = data;
    if (smallest.length <= (options.targetSize ?? Infinity)) break;
  }
  /* eslint-enable no-await-in-loop */
  return {
    data: smallest as Buffer,
    original: bytes[0],
    originalSize: bytes.reduce((total, file) => total + file.length, 0),
  };
}

function finishResult(
  { original, originalSize, data: compressed }: Compressed,
  options: Options,
  startTime: number
):
  | Promise<(Buffer & CompressResult) | CompressFileResult>
  | (Buffer & CompressResult) {
  const useOriginal =
    options.returnOriginalIfLarger === true &&
    compressed.length >= original.length;
  const chosen = useOriginal ? original : compressed;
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

type NativeJob<T> = {
  inputs: readonly PdfSource[];
  engine: Exclude<Engine, 'ghostscript'>;
  maxBytes?: number;
  timeout: number;
  signal?: AbortSignal;
  work(
    binding: NativeBinding,
    bytes: Buffer[],
    signal: AbortSignal
  ): Promise<T>;
};

/** Run one job on the addon, or say why Ghostscript has to do it. */
async function runNative<T>(
  job: NativeJob<T>
): Promise<
  | { kind: 'done'; value: T }
  | { kind: 'fallback'; reason: string; sources?: PdfSource[] }
> {
  const { engine } = job;
  const binding = loadNativeBinding();
  if (!binding)
    return fail(engine, `no native binary (${nativeBindingName()})`);

  // The size cap routes big files to Ghostscript in `auto`; forcing
  // `native` means the caller accepts the memory cost.
  const maxBytes =
    engine === 'auto' ? (job.maxBytes ?? DEFAULT_NATIVE_MAX_BYTES) : Infinity;
  const deadline = openDeadline(job.timeout, job.signal);
  try {
    deadline.signal.throwIfAborted();
    const inputs = await deadline.race(Promise.all(job.inputs.map(openInput)));
    const sources = inputs.map((input) => input.source);
    const size = inputs.reduce((total, input) => total + input.size, 0);
    if (size > maxBytes) {
      return {
        kind: 'fallback',
        reason: `input of ${size} bytes over nativeMaxBytes ${maxBytes}`,
        sources,
      };
    }

    const outcome = await deadline.race(
      runReserved(inputs, deadline.signal, (bytes) =>
        job.work(binding, bytes, deadline.signal)
      )
    );
    if ('done' in outcome) return { kind: 'done', value: outcome.done };
    if (engine === 'auto') {
      return { kind: 'fallback', reason: outcome.refused, sources };
    }
    throw new CompressPdfError(`Native compression failed: ${outcome.refused}`);
  } catch (error) {
    if (error instanceof CompressPdfError) throw error;
    const message = error instanceof Error ? error.message : String(error);
    throw new CompressPdfError(`Native compression failed: ${message}`, error);
  } finally {
    deadline.close();
  }
}

/**
 * Try the native engine. Throws only in `native` mode or on errors that
 * Ghostscript would hit too (missing file, abort, timeout, page past the end).
 */
export async function compressNative(run: NativeRun): Promise<NativeOutcome> {
  const { options, engine } = run;
  const blocker = nativeBlocker(options);
  if (blocker) return fail(engine, blocker);

  const outcome = await runNative({
    inputs: run.inputs,
    engine,
    maxBytes: options.nativeMaxBytes,
    timeout: run.timeout,
    signal: options.signal,
    async work(binding, bytes, signal) {
      try {
        return await compressBytes(binding, bytes, run, signal);
      } catch (error) {
        const count = /^COMPRESS_PDF_PAGES: (\d+)/.exec(
          error instanceof Error ? error.message : ''
        );
        if (count && options.pages !== undefined) {
          assertPagesWithin(options.pages, Number(count[1]));
        }
        throw error;
      }
    },
  });
  if (outcome.kind === 'fallback') return outcome;
  return {
    kind: 'done',
    result: await finishResult(outcome.value, options, run.startTime),
  };
}

/** Inspect a PDF with the native engine, with the same fallback rules. */
export function analyzeNative(
  file: PdfSource,
  options: {
    engine: Exclude<Engine, 'ghostscript'>;
    pdfPassword?: string;
    timeout: number;
    signal?: AbortSignal;
  }
): ReturnType<typeof runNative<NativeAnalysis>> {
  return runNative({
    inputs: [file],
    engine: options.engine,
    timeout: options.timeout,
    signal: options.signal,
    work: (binding, [bytes]) =>
      binding.analyze(bytes, options.pdfPassword || undefined),
  });
}
