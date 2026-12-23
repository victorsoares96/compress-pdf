import fs from 'fs';
import path from 'path';
import compress from '../src/compress';
import type { Options } from '../src/types';
import * as testHelper from './test.helper';

// Timeouts: Ghostscript needs 30-60 s per example PDF on a CI runner. 180 s is
// longer than the library's own 120 s, so a real hang fails with its error.
describe('compress', () => {
  it('should compress a pdf file', async () => {
    const originalFilePath = path.resolve(
      __dirname,
      '../examples/A17_FlightPlan.pdf'
    );

    const originalFile = await fs.promises.readFile(originalFilePath);
    const originalPDF = await testHelper.parsePDF({ data: originalFile });

    const compressedFile = await compress(originalFilePath);
    const compressedPDF = await testHelper.parsePDF({ data: compressedFile });

    expect(compressedFile.length).toBeLessThan(originalFile.length);
    expect(compressedPDF.numpages).toEqual(originalPDF.numpages);
    expect(compressedPDF.numrender).toEqual(originalPDF.numrender);
    expect(compressedPDF.text).toEqual(originalPDF.text);
  }, 180000);

  it('keeps defaults when optional fields are passed as undefined (e.g. from CLI)', async () => {
    const originalFilePath = path.resolve(
      __dirname,
      '../examples/A17_FlightPlan.pdf'
    );
    const compressedFile = await compress(originalFilePath, {
      resolution: undefined,
      gsModule: undefined,
      imageQuality: undefined,
      compatibilityLevel: undefined,
      pdfPassword: undefined,
      removePasswordAfterCompression: undefined,
    } as Options);
    expect(compressedFile.length).toBeGreaterThan(100);
  }, 180000);

  it('should compress a protected pdf file', async () => {
    const originalFilePath = path.resolve(
      __dirname,
      '../examples/A17_FlightPlan-protected.pdf'
    );

    const originalFile = await fs.promises.readFile(originalFilePath);
    const originalPDF = await testHelper.parsePDF({
      data: originalFile,
      password: 'a17',
    });

    const compressedFile = await compress(originalFilePath, {
      pdfPassword: 'a17',
    });
    const compressedPDF = await testHelper.parsePDF({
      data: compressedFile,
      password: 'a17',
    });

    expect(compressedFile.length).toBeLessThan(originalFile.length);
    expect(compressedPDF.numpages).toEqual(originalPDF.numpages);
    expect(compressedPDF.numrender).toEqual(originalPDF.numrender);
    expect(compressedPDF.text).toEqual(originalPDF.text);
  }, 180000);
});
