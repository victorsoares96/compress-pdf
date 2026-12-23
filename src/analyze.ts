import { analyzeNative } from './native';
import type {
  AnalyzeOptions,
  PdfAnalysis,
  PdfKind,
  PdfSource,
  Resolution,
} from './types';

const DEFAULT_TIMEOUT = 120_000;

/**
 * Scanned means the file is mostly images: no fonts, or fewer than
 * one font for every ten images. A font on a scan still counts as scanned.
 */
export function classifyPdf(images: number, fonts: number): PdfKind {
  if (images >= 1 && (fonts === 0 || fonts * 10 <= images)) {
    return 'scanned';
  }
  if (images === 0 && fonts >= 1) {
    return 'vector';
  }
  return 'mixed';
}

export function presetForKind(kind: PdfKind): Resolution {
  if (kind === 'scanned') return 'screen';
  if (kind === 'vector') return 'printer';
  return 'ebook';
}

function estimatedGain(kind: PdfKind): number {
  if (kind === 'scanned') return 0.6;
  if (kind === 'vector') return 0.1;
  return 0.3;
}

/**
 * Inspect a PDF: pages, images, highest image DPI, fonts, and a kind
 * (`scanned`, `vector`, or `mixed`).
 */
async function analyze(
  file: PdfSource,
  options?: AnalyzeOptions
): Promise<PdfAnalysis> {
  const { pages, images, fonts, maxImageDpi } = await analyzeNative(file, {
    pdfPassword: options?.pdfPassword,
    timeout: options?.timeout ?? DEFAULT_TIMEOUT,
    signal: options?.signal,
  });
  const kind = classifyPdf(images, fonts);
  return {
    pages,
    images,
    maxImageDpi: maxImageDpi ?? null,
    fonts,
    kind,
    estimatedGain: estimatedGain(kind),
  };
}

export default analyze;
