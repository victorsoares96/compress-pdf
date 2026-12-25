import { Readable } from 'node:stream';
import { classifyPdf, presetForKind } from './analyze';
import { assertMetadata } from './metadata';
import { compressNative } from './native';
import { parsePages } from './pages';
import { listSources } from './pdf-source';
import {
  VALID_RESOLUTIONS,
  CompressPdfError,
  type CompressFileResult,
  type CompressResult,
  type Options,
  type PdfSource,
} from './types';

const DEFAULT_IMAGE_QUALITY = 100;
const DEFAULT_TIMEOUT = 120_000;

/** Oldest version that can be written: scans become JBIG2, from PDF 1.4. */
const MIN_COMPATIBILITY_LEVEL = 1.4;

function assertPositiveBytes(name: string, value: number | undefined): void {
  if (value !== undefined && !(Number.isFinite(value) && value > 0)) {
    throw new CompressPdfError(
      `${name} must be a positive number of bytes, got ${value}`
    );
  }
}

/** Validate the options before any work starts. */
function validateOptions(options: Options, inputs: number): void {
  const {
    resolution = 'ebook',
    imageQuality = DEFAULT_IMAGE_QUALITY,
    compatibilityLevel,
  } = options;
  if (resolution !== 'auto' && !VALID_RESOLUTIONS.includes(resolution)) {
    throw new CompressPdfError(
      `Invalid resolution "${String(resolution)}". Must be one of: ${VALID_RESOLUTIONS.join(', ')}`
    );
  }
  if (
    !Number.isFinite(imageQuality) ||
    imageQuality < 1 ||
    imageQuality > 600
  ) {
    throw new CompressPdfError(
      `imageQuality must be between 1 and 600, got ${imageQuality}`
    );
  }
  if (
    compatibilityLevel !== undefined &&
    !(compatibilityLevel >= MIN_COMPATIBILITY_LEVEL && compatibilityLevel <= 2)
  ) {
    throw new CompressPdfError(
      `compatibilityLevel must be between ${MIN_COMPATIBILITY_LEVEL} and 2.0, got ${compatibilityLevel}`
    );
  }
  assertPositiveBytes('targetSize', options.targetSize);
  assertMetadata(options.setMetadata);
  // Ignoring it would hand back a file that is not PDF/A.
  if ((options as { pdfa?: unknown }).pdfa !== undefined) {
    throw new CompressPdfError(
      'pdfa is no longer supported. compress-pdf@0.7.0 can still write PDF/A, with Ghostscript.'
    );
  }

  if (inputs === 1) return;
  if (options.pages !== undefined) {
    throw new CompressPdfError(
      'pages cannot be used when compressing more than one PDF'
    );
  }
  if (resolution === 'auto') {
    throw new CompressPdfError('resolution auto needs a single PDF');
  }
  if (options.returnOriginalIfLarger) {
    throw new CompressPdfError(
      'returnOriginalIfLarger cannot be used when compressing more than one PDF'
    );
  }
}

/**
 * Compress a PDF file.
 * A list of files is joined in that order.
 *
 * @param file - Path, bytes, stream, or a list of those.
 * @param options - Compression options. When `output` is set, the PDF is
 *          written to that path and its bytes are not returned.
 */
async function compress(
  file: PdfSource | readonly PdfSource[],
  options: Options & { output: string }
): Promise<CompressFileResult>;
async function compress(
  file: PdfSource | readonly PdfSource[],
  options?: Options
): Promise<Buffer & CompressResult>;
async function compress(
  file: PdfSource | readonly PdfSource[],
  options: Options = {}
): Promise<(Buffer & CompressResult) | CompressFileResult> {
  const startTime = Date.now();
  const inputs = listSources(file);
  const pages =
    options.pages !== undefined ? parsePages(options.pages) : undefined;
  validateOptions(options, inputs.length);

  return compressNative({
    inputs,
    options: { ...options, pages },
    resolution: options.resolution ?? 'ebook',
    imageQuality: options.imageQuality ?? DEFAULT_IMAGE_QUALITY,
    timeout: options.timeout ?? DEFAULT_TIMEOUT,
    startTime,
    presetFor: ({ images, fonts }) => presetForKind(classifyPdf(images, fonts)),
  });
}

/**
 * Compress a PDF and return a stream of the finished file.
 * The stream starts only after compression ends. `output` is rejected.
 */
export async function compressStream(
  file: PdfSource | readonly PdfSource[],
  options?: Options
): Promise<Readable & CompressResult> {
  if (typeof options?.output === 'string') {
    throw new CompressPdfError('output cannot be used with compressStream');
  }
  const result = await compress(file, options);
  const stream = Readable.from([result], { objectMode: false });
  Object.defineProperties(stream, {
    originalSize: { value: result.originalSize, enumerable: false },
    compressedSize: { value: result.compressedSize, enumerable: false },
    compressionRatio: { value: result.compressionRatio, enumerable: false },
    duration: { value: result.duration, enumerable: false },
  });
  return stream as Readable & CompressResult;
}

export default compress;
