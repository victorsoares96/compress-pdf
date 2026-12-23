import type { Readable } from 'node:stream';
import type { ReadableStream as WebReadableStream } from 'node:stream/web';

/**
 * Where a PDF can come from.
 * A stream is read to the end before compression starts.
 */
export type PdfSource =
  | string
  | Buffer
  | Uint8Array
  | ArrayBuffer
  | Readable
  | WebReadableStream<Uint8Array>;

export const VALID_RESOLUTIONS = [
  'screen',
  'ebook',
  'printer',
  'prepress',
  'default',
] as const;

export type Resolution = (typeof VALID_RESOLUTIONS)[number];

/**
 * `auto` is not a preset. `compress` turns it into
 * `screen`, `ebook`, or `printer` after `analyze`.
 */
export type ResolutionSetting = Resolution | 'auto';

export type PdfKind = 'scanned' | 'vector' | 'mixed';

/**
 * What a PDF is made of. `estimatedGain` is a rough guess of how much
 * compression might save, from 0 to 1, not a measured result.
 */
export type PdfAnalysis = {
  pages: number;
  images: number;
  /** Highest image DPI found, or null when the PDF has no images. */
  maxImageDpi: number | null;
  fonts: number;
  kind: PdfKind;
  estimatedGain: number;
};

export type AnalyzeOptions = {
  pdfPassword?: string;
  timeout?: number;
  signal?: AbortSignal;
};

/**
 * Document info written onto the compressed PDF.
 * Omitted fields are left as they are, unless metadata is being cleared.
 */
export type PdfMetadata = {
  title?: string;
  author?: string;
  subject?: string;
  keywords?: string;
};

export type Options = {
  /**
   * PDF version of the output, from 1.4 to 2.0. By default the version of the
   * input is kept, and is at least 1.5. A version older than the features the
   * file uses is rejected. Under 1.5 the file is a little larger.
   */
  compatibilityLevel?: number;
  /**
   * How hard to compress images. Default is `ebook`.
   *
   * - `screen`: smallest file.
   * - `ebook`: good on screens.
   * - `printer`: good on paper.
   * - `prepress`: almost no visible loss.
   * - `default`: like `prepress`, and images keep their resolution.
   * - `auto`: looks at the PDF and picks `screen` (scanned), `ebook` (mixed),
   *   or `printer` (vector).
   */
  resolution?: ResolutionSetting;
  /**
   * Resolution of images, in DPI, from 1 to 600. Default is `100`.
   * Images are never enlarged. Black and white scans keep twice this
   * resolution, so text stays readable.
   */
  imageQuality?: number;
  /**
   * The pdf password
   */
  pdfPassword?: string;
  /**
   * Write the PDF without its password. Otherwise the output is protected
   * with `pdfPassword`: AES-256, or AES-128 with a `compatibilityLevel`
   * under 1.7.
   */
  removePasswordAfterCompression?: boolean;
  /**
   * How long to wait, in milliseconds. Default is 120000 (2 minutes).
   * 0 means no limit.
   */
  timeout?: number;
  /**
   * Stops waiting when aborted. A file already being compressed keeps its
   * thread until it ends.
   */
  signal?: AbortSignal;
  /**
   * When true, return the original PDF if the output is larger than or
   * equal to the input. Default is `false`.
   */
  returnOriginalIfLarger?: boolean;
  /**
   * Write the compressed PDF to this path instead of returning the bytes.
   */
  output?: string;
  /**
   * Maximum compressed size in bytes. When set, tries up to 6 settings and returns the first result that fits, or the smallest
   * attempt if none fit.
   */
  targetSize?: number;
  /**
   * Clear title, author, subject, keywords, and creator on the compressed PDF.
   * Default is `false`. Producer and dates stay.
   */
  stripMetadata?: boolean;
  /**
   * Replace document info on the compressed PDF.
   * With `stripMetadata` or `sanitize`, fields you omit are cleared.
   */
  setMetadata?: PdfMetadata;
  /**
   * Clear all document info, including producer, dates and XMP metadata.
   * Does not remove links, forms, or annotations.
   * Default is `false`.
   */
  sanitize?: boolean;
  /**
   * Pages to keep, numbered from 1. Example: `1-3,5`.
   * Omitted by default, so the whole PDF is compressed.
   * The written order is the output order, including a backwards range such as `5-1`.
   */
  pages?: string;
};

/**
 * Options for an HTTP upload handler.
 * `bodyLimit` is the maximum request body in bytes.
 * Fastify uses it as the route limit. Next.js defaults to 20 MiB
 * when it is omitted. Express still applies the `express.raw` limit
 * while it reads the body; `bodyLimit` is checked again on that buffer.
 */
export type UploadOptions = Options & {
  bodyLimit?: number;
};

/**
 * Result of a PDF compression operation.
 */
export type CompressResult = {
  /** Original file size in bytes */
  originalSize: number;
  /** Compressed file size in bytes */
  compressedSize: number;
  /** Compression ratio (e.g., 0.65 means 35% smaller) */
  compressionRatio: number;
  /** Time taken in milliseconds */
  duration: number;
};

/**
 * Result when `output` is set: metadata plus the absolute output path.
 */
export type CompressFileResult = CompressResult & {
  /** Absolute path written by compression */
  output: string;
};

/**
 * Options for `split`. `concurrency` is how many pages are
 * compressed at once. Omitted means the CPU count, capped at 4.
 * An explicit value must be from 1 to 8. `1` runs one page at a time.
 */
export type SplitOptions = Options & {
  concurrency?: number;
};

/**
 * One compressed file per page. `files` are absolute paths.
 * `files` follows the requested page order.
 */
export type SplitResult = {
  files: string[];
  duration: number;
};

/**
 * Custom error class for compress-pdf errors.
 */
export class CompressPdfError extends Error {
  constructor(
    message: string,
    public readonly cause?: unknown
  ) {
    super(message);
    this.name = 'CompressPdfError';
  }
}
