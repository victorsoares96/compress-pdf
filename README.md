# compress-pdf

Compress, join, and split PDF files in Node.js. The engine is written in Rust and comes with the package: no download during install, no other program to run, no temporary files.

```sh
npm install compress-pdf
```

| PDF                             | Original | 0.7.0 (`legacy`) | 1.0.0               |
| ------------------------------- | -------- | ---------------- | ------------------- |
| Photo book, 292 pages           | 12.4 MB  | 4.3 MB in 5.4 s  | **2.5 MB in 0.3 s** |
| Scanned maps, 14 pages          | 24.5 MB  | 5.2 MB in 5.3 s  | **5.0 MB in 2.1 s** |
| Report with images, 24 pages    | 18.5 MB  | 3.8 MB in 3.8 s  | **3.7 MB in 1.3 s** |
| Black and white scan, 618 pages | 20.7 MB  | 8.1 MB in 72 s   | **8.0 MB in 3.8 s** |

Default settings, on the same desktop computer. PDFs with few images get little smaller, and 0.7.0 can compress them more.

**Requirements:** Node.js 20 or newer, on Linux (glibc 2.31 or newer, or musl), macOS, or Windows, x64 or arm64.

Coming from 0.7.0 or older? See [Moving from 0.7.0](#moving-from-070).

## Usage

```ts
import { compress } from 'compress-pdf';

// Write a file
const result = await compress('input.pdf', { output: 'compressed.pdf' });
console.log(result.originalSize, result.compressedSize);

// Or get a Buffer
const buffer = await compress('input.pdf');
```

The input is a path, a `Buffer`, a `Uint8Array`, an `ArrayBuffer`, a Node.js stream, or a web stream. Both results have `originalSize`, `compressedSize`, `compressionRatio` (`0.65` means 35% smaller), and `duration` in milliseconds.

| Function                         | What it does                                                                                 |
| -------------------------------- | -------------------------------------------------------------------------------------------- |
| `compress(input, options)`       | Compresses a PDF, or joins a list of PDFs.                                                   |
| `compressStream(input, options)` | Same, but returns a Node.js stream. It starts after compression ends.                        |
| `split(input, options)`          | Writes one compressed file per page.                                                         |
| `analyze(input)`                 | Reports pages, images, highest image DPI, fonts, and kind (`scanned`, `vector`, or `mixed`). |

## Options

| Option                           | Default      | Description                                                                                                                           |
| -------------------------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------- |
| `resolution`                     | `ebook`      | How hard to compress images. See [presets](#presets).                                                                                 |
| `imageQuality`                   | `100`        | Image resolution in DPI, from `1` to `600`. Images are never enlarged. Black and white scans keep twice that, so text stays readable. |
| `targetSize`                     |              | Maximum size in bytes. Tries up to 6 settings, each one stronger, and returns the first that fits, or the smallest.                   |
| `returnOriginalIfLarger`         | `false`      | Returns the original when the result is not smaller.                                                                                  |
| `output`                         |              | Path to write. Without it, you get a `Buffer`.                                                                                        |
| `pages`                          | all          | Pages to keep, in output order, such as `1-3,5` or `5-1`.                                                                             |
| `pdfPassword`                    |              | Opens a protected PDF. The output is protected with the same password.                                                                |
| `removePasswordAfterCompression` | `false`      | Writes the output without a password.                                                                                                 |
| `stripMetadata`                  | `false`      | Clears title, author, subject, keywords, and creator.                                                                                 |
| `sanitize`                       | `false`      | Clears all document info, also producer, dates, and XMP. Links, forms, and annotations stay.                                          |
| `setMetadata`                    |              | Sets `title`, `author`, `subject`, and `keywords`.                                                                                    |
| `compatibilityLevel`             | as the input | PDF version, from `1.4` to `2.0`. When omitted, at least `1.5`.                                                                       |
| `timeout`                        | `120000`     | How long to wait, in milliseconds. `0` means no limit.                                                                                |
| `signal`                         |              | `AbortSignal` that stops the wait.                                                                                                    |

### Presets

| `resolution` | Use it for                                                                                   |
| ------------ | -------------------------------------------------------------------------------------------- |
| `screen`     | The smallest file.                                                                           |
| `ebook`      | Reading on screens.                                                                          |
| `printer`    | Printing.                                                                                    |
| `prepress`   | Almost no visible loss.                                                                      |
| `default`    | Like `prepress`, and images keep their resolution.                                           |
| `auto`       | Looks at the PDF: `screen` for scans, `printer` for text and drawings, `ebook` for the rest. |

A preset sets the JPEG quality. All but `default` also reduce images to `imageQuality`, so raise it for printing.

## Examples

```ts
import { compress, split } from 'compress-pdf';

// Join
await compress(['a.pdf', 'b.pdf'], { output: 'joined.pdf' });

// One file per page. %d is the page number
await split('input.pdf', { output: 'pages/page-%d.pdf' });

// Good for paper
await compress('input.pdf', {
  resolution: 'printer',
  imageQuality: 300,
  output: 'print.pdf',
});

// Fit in 500 kB
await compress('input.pdf', { targetSize: 500_000, output: 'small.pdf' });

// Clear the document info and set a new title
await compress('input.pdf', {
  sanitize: true,
  setMetadata: { title: 'Report' },
  output: 'clean.pdf',
});
```

- **Join** keeps bookmarks, links, forms, and attachments, but not accessibility tags and page labels. It does not work with `pages`, `resolution: 'auto'`, or `returnOriginalIfLarger`.
- **`pages`** drops bookmarks, accessibility tags, and page labels.
- **`split`** also takes `concurrency`, from 1 to 8. If one page fails, no file is left behind.

## Command line

```sh
npx compress-pdf -f input.pdf -o output.pdf
npx compress-pdf -f a.pdf -f b.pdf -o joined.pdf
npx compress-pdf -f input.pdf -o page-%d.pdf --pages 1-3
npx compress-pdf --batch ./scans -o ./compressed
cat input.pdf | npx compress-pdf -f - -o - > output.pdf
```

Most options have a flag with the same name, such as `--targetSize 500000`. For metadata, use `--title`, `--author`, `--subject`, and `--keywords`. For a password, prefer the `COMPRESS_PDF_PASSWORD` variable: a flag stays in the shell history. Run `npx compress-pdf --help` for the full list. The exit code is `1` when something fails.

## HTTP adapters

Handlers for Express, Fastify, and the Next.js App Router. The request body is the PDF (`Content-Type: application/pdf`), and so is the response. They take the same options, except `output`.

```ts
// Express
import express from 'express';
import { compressPdf } from 'compress-pdf/express';

const app = express();
app.post(
  '/compress',
  express.raw({ type: 'application/pdf', limit: '20mb' }),
  compressPdf()
);
```

```ts
// Fastify
import Fastify from 'fastify';
import { compressPdf } from 'compress-pdf/fastify';

const app = Fastify();
app.post('/compress', compressPdf({ bodyLimit: 20 * 1024 * 1024 }));
```

```ts
// Next.js: app/compress/route.ts
import { compressPdf } from 'compress-pdf/next';

export const POST = compressPdf({ bodyLimit: 20 * 1024 * 1024 });
```

The response has the headers `X-Original-Size`, `X-Compressed-Size`, and `X-Compression-Ratio`. An upload over the limit gets a 413, and a PDF that cannot be compressed gets a 500 with the reason. Without `bodyLimit`, Fastify uses the limit of the app, and Next.js uses 20 MiB.

### High demand

Other routes keep answering while PDFs are compressed. But one PDF already uses several CPU cores, so more at once means a longer wait, not more speed. The adapters do not limit how many wait, and each one keeps its body in memory. Set a limit before the body is read:

```ts
import { availableParallelism } from 'node:os';
import type { RequestHandler } from 'express';

const max = availableParallelism() * 2;
let active = 0;

// app.post('/compress', limitActive, express.raw(...), compressPdf());
export const limitActive: RequestHandler = (_req, res, next) => {
  if (active >= max) {
    res.set('Retry-After', '2').status(503).end();
    return;
  }
  active += 1;
  res.once('close', () => {
    active -= 1;
  });
  next();
};
```

As an example, with 4 CPUs and this limit, an API handled about 8 reports of 20 photos (5.7 MB) per second, with a peak of 234 MB. Do not use a short `timeout` for this: a PDF that has started is compressed to the end, even if nobody waits for it. When the answer can wait, use a job queue.

## Errors and limits

- Failures throw `CompressPdfError`, also for a missing or wrong password.
- A damaged PDF is repaired only when nothing is missing. Otherwise it is rejected, so no page is lost without notice.
- A digital signature is not valid after compression, because the file changes.
- Text and drawings are not rewritten. Lab, DeviceN, and JPEG 2000 images, and images with 2, 4, or 16 bits per sample, stay as they are.
- A call uses 1.5 to 3 times the size of its input in memory, plus up to 256 MB for open images.

| Variable                        | Effect                                                                                                                                                 |
| ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `COMPRESS_PDF_PASSWORD`         | PDF password for the command line. `--pdfPassword` wins over it.                                                                                       |
| `COMPRESS_PDF_NATIVE_MEMORY_MB` | Memory shared by the compressions running at once, counted as 3 times each input. The others wait. It is not a limit for the process. Default: `1024`. |
| `COMPRESS_PDF_NATIVE_PATH`      | A `.node` file to use instead of the one in the package.                                                                                               |

## Moving from 0.7.0

Version 0.7.0 was the last one that ran Ghostscript. To stay on it, use the `legacy` tag: `npm install compress-pdf@legacy`.

- `gsModule`, `getBinPath`, `COMPRESS_PDF_BIN_PATH`, and `COMPRESS_PDF_SKIP_DOWNLOAD` are gone. Remove them.
- `pdfa` is gone, and passing it is an error. To write PDF/A, use 0.7.0.
- `compatibilityLevel` was `1.4` by default. Now the version of the input is kept, at least `1.5`.
- Missing fonts are not added to the PDF.
- A PDF with few images can come out larger than with 0.7.0. Form fields, which 0.7.0 could remove, are kept.
- Error messages are different.

## License

[MIT](https://github.com/victorsoares96/compress-pdf/blob/master/LICENSE). More scripts are in the [examples folder](https://github.com/victorsoares96/compress-pdf/tree/master/examples).
