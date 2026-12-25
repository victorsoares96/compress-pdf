import fs from 'fs';
import os from 'os';
import path from 'path';
import { PDFParse } from 'pdf-parse';
import { vi } from 'vitest';
import type { NativeBinding } from '../src/native';

export type ParsedPdf = {
  numpages: number;
  numrender: number;
  text: string;
};

export async function parsePDF(src: {
  data: Buffer | Uint8Array;
  password?: string;
}): Promise<ParsedPdf> {
  const parser = new PDFParse({
    data: src.data,
    password: src.password,
  });

  try {
    const result = await parser.getText();
    return {
      numpages: result.total,
      numrender: result.pages.length,
      text: result.text,
    };
  } finally {
    await parser.destroy();
  }
}

const STATS = {
  byteDeduped: 0,
  pixelDeduped: 0,
  imagesTotal: 0,
  recompressed: 0,
};

/** What the addon returns for a finished file. */
export function finished(data: Buffer): {
  data: Buffer;
  stats: typeof STATS;
} {
  return { data, stats: STATS };
}

export const OUTPUT = Buffer.from('%PDF-1.7 output\n');

/** Bigger than `OUTPUT`. */
export const INPUT = Buffer.from('%PDF-1.4\nan input bigger than the output\n');

/** An addon that does no work. `analyze` reports 10 pages with fonts only. */
export function fakeBinding(impl?: NativeBinding['compress']) {
  return {
    analyze: vi.fn<NativeBinding['analyze']>(async () => ({
      pages: 10,
      images: 0,
      fonts: 2,
      maxImageDpi: null,
    })),
    compress: vi.fn<NativeBinding['compress']>(
      // A new Buffer each time: compress() adds properties to it.
      impl ?? (async () => finished(Buffer.from(OUTPUT)))
    ),
  };
}

export function tempDir(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'compress-pdf-test-'));
}
