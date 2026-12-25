import { CompressPdfError, type PdfMetadata } from './types';

const METADATA_KEYS = ['title', 'author', 'subject', 'keywords'] as const;

export function assertMetadata(metadata: PdfMetadata | undefined): void {
  if (metadata === undefined) return;
  if (typeof metadata !== 'object' || metadata === null) {
    throw new CompressPdfError('setMetadata must be an object');
  }

  METADATA_KEYS.forEach((key) => {
    const value = metadata[key];
    if (value !== undefined && typeof value !== 'string') {
      throw new CompressPdfError(`setMetadata.${key} must be a string`);
    }
  });
}
